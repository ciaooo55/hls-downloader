import { describe, expect, it } from 'vitest'

import {
  PAUSED_FOLLOW_UP_RECHECK_MS,
  PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY,
  PAUSED_HANDOFF_RESOLUTION_MS,
  PausedHandoffFollowUpStore,
  hasStableFollowUpIdentity,
  matchesFollowUpDownloadIdentity,
  normalizePausedHandoffFollowUps,
  selectFollowUpDownloadCandidate,
  stepPausedHandoffFollowUp,
  type FollowUpStorageArea,
  type PausedHandoffFollowUp,
} from './pausedHandoffFollowups'

class MemoryStorage implements FollowUpStorageArea {
  values: Record<string, unknown> = {}
  sets = 0

  async get(key: string): Promise<Record<string, unknown>> {
    return { [key]: this.values[key] }
  }

  async set(items: Record<string, unknown>): Promise<void> {
    this.sets += 1
    Object.assign(this.values, items)
  }
}

class DelayedFirstSetStorage extends MemoryStorage {
  private first = true
  private releaseFirst!: () => void
  private readonly firstGate = new Promise<void>(resolve => { this.releaseFirst = resolve })
  private markFirstStarted!: () => void
  readonly firstStarted = new Promise<void>(resolve => { this.markFirstStarted = resolve })

  allowFirst() { this.releaseFirst() }

  override async set(items: Record<string, unknown>): Promise<void> {
    this.sets += 1
    if (this.first) {
      this.first = false
      this.markFirstStarted()
      await this.firstGate
    }
    Object.assign(this.values, items)
  }
}

class FailingFirstGetStorage extends MemoryStorage {
  private failNextGet = true

  override async get(key: string): Promise<Record<string, unknown>> {
    if (this.failNextGet) {
      this.failNextGet = false
      throw new Error('storage temporarily unavailable')
    }
    return super.get(key)
  }
}

function followUp(overrides: Partial<PausedHandoffFollowUp> = {}): PausedHandoffFollowUp {
  return {
    downloadId: 7, handoffId: 'handoff-1', phase: 'resolution',
    deadline: 130_000, createdAt: 10_000, ...overrides,
  }
}

describe('paused handoff follow-up store', () => {
  it('restores an unknown receipt by request key without storing request credentials', async () => {
    const storage = new MemoryStorage()
    const first = new PausedHandoffFollowUpStore(storage)
    await first.remember(followUp({ handoffId: '', clientRequestId: 'download:lost-reply' }))
    const restarted = new PausedHandoffFollowUpStore(storage)
    await restarted.hydrate()
    const [record] = restarted.list()
    expect(record.clientRequestId).toBe('download:lost-reply')
    expect(stepPausedHandoffFollowUp(record, {}, 140_000, 60_000).kind).toBe('keep-paused')
    expect(stepPausedHandoffFollowUp(record, { id: 'durable', status: 'pending' }, 140_000, 60_000).kind).toBe('remove-download')
    await restarted.drop('download:lost-reply')
    expect(restarted.list()).toEqual([])
  })
  it('rehydrates persisted follow-ups and skips malformed rows after a restart', async () => {
    const storage = new MemoryStorage()
    storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY] = [
      followUp(),
      { downloadId: 9, handoffId: '' },
      { downloadId: 8, handoffId: 'handoff-2', phase: 'readiness', deadline: 5 },
      followUp({ handoffId: 'handoff-1', downloadId: 99 }),
    ]
    const store = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => 4_000)
    await store.hydrate()
    expect(store.list()).toEqual([
      followUp({ handoffId: 'handoff-2', downloadId: 8, phase: 'readiness', deadline: 5, createdAt: 4_000 }),
      followUp({ deadline: 129_000, createdAt: 4_000 }),
    ])
  })

  it('does not overwrite unread durable follow-ups after a transient storage failure', async () => {
    const storage = new FailingFirstGetStorage()
    storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY] = [
      followUp({ handoffId: 'persisted', downloadId: 1, deadline: 100_000 }),
    ]
    const store = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => 20_000)

    await store.remember({
      downloadId: 2,
      handoffId: 'live',
      phase: 'resolution',
      deadline: 110_000,
    })

    expect(storage.sets).toBe(0)
    expect(storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY]).toEqual([
      followUp({ handoffId: 'persisted', downloadId: 1, deadline: 100_000 }),
    ])
    expect(store.list().map(item => item.handoffId)).toEqual(['live'])

    await store.hydrate()
    expect(store.list().map(item => item.handoffId)).toEqual(['persisted', 'live'])
    expect((storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY] as PausedHandoffFollowUp[])
      .map(item => item.handoffId)).toEqual(['persisted', 'live'])
  })

  it('upserts one record per handoff without discarding unresolved browser ownership', async () => {
    const storage = new MemoryStorage()
    const store = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => 1_000)
    await store.remember({ downloadId: 1, handoffId: 'handoff-1', phase: 'resolution', deadline: 61_000 })
    await store.remember({ downloadId: 1, handoffId: 'handoff-1', phase: 'readiness', deadline: 62_000 })
    expect(store.list()).toEqual([
      { downloadId: 1, handoffId: 'handoff-1', phase: 'readiness', deadline: 62_000, createdAt: 1_000 },
    ])
    for (let index = 0; index < 29; index += 1) {
      await store.remember({ downloadId: index, handoffId: `handoff-${index}`, phase: 'resolution', deadline: 63_000 })
    }
    expect(store.list().length).toBe(29)
    expect(storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY]).toHaveLength(29)
  })

  it('serializes whole-list persistence so an older snapshot cannot erase a newer handoff', async () => {
    const storage = new DelayedFirstSetStorage()
    let now = 1_000
    const store = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => now++)

    const first = store.remember({ downloadId: 1, handoffId: 'handoff-1', phase: 'resolution', deadline: 61_000 })
    await storage.firstStarted
    const second = store.remember({ downloadId: 2, handoffId: 'handoff-2', phase: 'resolution', deadline: 62_000 })

    storage.allowFirst()
    await Promise.all([first, second])

    expect(store.list().map(item => item.handoffId)).toEqual(['handoff-1', 'handoff-2'])
    expect((storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY] as PausedHandoffFollowUp[])
      .map(item => item.handoffId)).toEqual(['handoff-1', 'handoff-2'])
  })

  it('drops a finished follow-up without writing again for unknown ids', async () => {
    const storage = new MemoryStorage()
    const store = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => 1_000)
    await store.drop('handoff-missing')
    expect(storage.sets).toBe(0)
    await store.remember({ downloadId: 3, handoffId: 'handoff-1', phase: 'resolution', deadline: 61_000 })
    await store.drop('handoff-1')
    expect(store.list()).toEqual([])
    expect(storage.values[PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY]).toEqual([])
  })
})

describe('paused handoff follow-up steps', () => {
  it.each([
    { id: 'failed-status', status: 'failed' },
    { id: 'failed', status: 'failed', presentation_ok: false },
    { id: 'failed-window', status: 'pending', presentation: 'failed' },
    { id: 'unpresentable', status: 'pending', presentation_mode: 'none' },
  ])('restores browser ownership when a recovered receipt could not be presented: %j', handoff => {
    expect(stepPausedHandoffFollowUp(followUp({ handoffId: '', clientRequestId: 'lost-receipt' }), handoff, 20_000, 60_000))
      .toEqual({ kind: 'resume-download' })
  })

  it.each(['pending', 'accepted', 'rejected', 'canceled'])('retains the desktop decision for a recovered %s receipt', status => {
    expect(stepPausedHandoffFollowUp(followUp({ handoffId: '', clientRequestId: 'lost-receipt' }), { id: 'received', status }, 20_000, 60_000))
      .toEqual({ kind: 'remove-download' })
  })

  it('retains cleanup ownership across restart without waiting for task progress or resuming on cancel', async () => {
    const storage = new MemoryStorage()
    const store = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => 10_000)
    await store.remember(followUp({ phase: 'cleanup' }))
    const restarted = new PausedHandoffFollowUpStore(storage, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY, () => 20_000)
    await restarted.hydrate()
    const [record] = restarted.list()
    expect(record.phase).toBe('cleanup')
    for (const handoff of [{}, { status: 'pending' }, { status: 'canceled' }, { status: 'accepted', task_downloaded_bytes: 0 }]) {
      expect(stepPausedHandoffFollowUp(record, handoff, 20_000, 60_000)).toEqual({ kind: 'remove-download' })
    }
  })
  it('keeps waiting while the desktop confirmation is pending and fresh', () => {
    const step = stepPausedHandoffFollowUp(followUp(), { status: 'pending' }, 129_999, 60_000)
    expect(step).toEqual({ kind: 'keep-paused', followUp: followUp() })
  })

  it('keeps the paused download when the local confirmation window elapses', () => {
    for (const handoff of [{ status: 'pending' }, {}]) {
      expect(stepPausedHandoffFollowUp(followUp(), handoff, 130_000, 60_000))
        .toEqual({ kind: 'keep-paused', followUp: followUp({ deadline: 190_000 }) })
    }
  })

  it('resumes the paused download when the user rejects or the handoff fails', () => {
    for (const status of ['rejected', 'canceled', 'expired', 'failed']) {
      expect(stepPausedHandoffFollowUp(followUp(), { status }, 20_000, 60_000))
        .toEqual({ kind: 'resume-download' })
    }
  })

  it('removes the paused download as soon as the accepted task proves progress', () => {
    const accepted = (handoff: Record<string, unknown>) =>
      stepPausedHandoffFollowUp(followUp(), { status: 'accepted', ...handoff }, 20_000, 60_000)
    expect(accepted({ task_status: 'done' })).toEqual({ kind: 'remove-download' })
    expect(accepted({ task_downloaded_bytes: 128 })).toEqual({ kind: 'remove-download' })
    expect(accepted({ task_stage: 'merging' })).toEqual({ kind: 'remove-download' })
  })

  it('resumes the paused download when the accepted task definitively failed', () => {
    expect(stepPausedHandoffFollowUp(followUp(), { status: 'accepted', task_status: 'failed' }, 20_000, 60_000))
      .toEqual({ kind: 'resume-download' })
  })

  it('keeps a restored browser download paused after desktop AV rejection', () => {
    const record = followUp({ phase: 'readiness' })
    for (const task_error_code of ['AV_THREAT', 'AV_SCAN_FAILED']) {
      const rejected = { status: 'accepted', task_status: 'failed', task_error_code }
      expect(stepPausedHandoffFollowUp(record, rejected, 140_000, 60_000)).toEqual({
        kind: 'keep-paused', followUp: { ...record, deadline: 200_000 },
      })
      expect(stepPausedHandoffFollowUp(record, { status: 'accepted', task_status: 'completed' }, 200_000, 60_000))
        .toEqual({ kind: 'remove-download' })
    }
  })

  it('keeps an accepted handoff parked on the readiness re-check cadence', () => {
    const step = stepPausedHandoffFollowUp(followUp(), { status: 'accepted' }, 20_000, 60_000)
    expect(step).toEqual({
      kind: 'keep-paused',
      followUp: followUp({ phase: 'readiness', deadline: 80_000 }),
    })
  })

  it('keeps a readiness record parked when the desktop is unreachable', () => {
    const parked = followUp({ phase: 'readiness', deadline: 40_000, createdAt: 9_000 })
    const step = stepPausedHandoffFollowUp(parked, {}, 50_000, 60_000)
    expect(step).toEqual({ kind: 'keep-paused', followUp: { ...parked, deadline: 110_000 } })
  })
})

describe('paused handoff follow-up normalization', () => {
  it('sorts by deadline and drops duplicate handoff ids', () => {
    const normalized = normalizePausedHandoffFollowUps([
      followUp({ handoffId: 'handoff-c', deadline: 200_000 }),
      followUp({ handoffId: 'handoff-a', deadline: 100_000 }),
      followUp({ handoffId: 'handoff-b', deadline: 150_000 }),
      followUp({ handoffId: 'handoff-a', deadline: 90_000 }),
    ], 1_000)
    expect(normalized.map(item => item.deadline)).toEqual([100_000, 126_000, 126_000])
  })

  it('bounds restored future timestamps after the system clock moves backward', () => {
    const now = 10_000
    const normalized = normalizePausedHandoffFollowUps([
      followUp({ handoffId: 'resolution', deadline: 10_000_000, createdAt: 9_000_000 }),
      followUp({ handoffId: 'readiness', phase: 'readiness', deadline: 10_000_000, createdAt: 8_000_000 }),
    ], now)
    const byId = Object.fromEntries(normalized.map(item => [item.handoffId, item]))

    expect(byId.resolution.deadline).toBe(now + PAUSED_HANDOFF_RESOLUTION_MS)
    expect(byId.readiness.deadline).toBe(now + PAUSED_FOLLOW_UP_RECHECK_MS)
    expect(byId.resolution.createdAt).toBe(now)
    expect(byId.readiness.createdAt).toBe(now)
  })

  it('normalizes valid download identity fingerprints and strips invalid/plaintext URL digests', () => {
    const digest = 'A'.repeat(64)
    const normalized = normalizePausedHandoffFollowUps([
      followUp({
        handoffId: 'valid-id',
        sessionId: 'sess-1',
        sourceStartedAt: '2026-10-29T00:00:00.000Z',
        sourceUrlDigest: digest,
        sourceFilename: 'C:\\Downloads\\movie.mp4',
        sourceTotalBytes: 4096,
      }),
      followUp({
        handoffId: 'plaintext-rejected',
        sourceStartedAt: '2026-10-29T00:00:00.000Z',
        sourceUrlDigest: 'https://secret.test/file.bin?token=super-secret',
        sourceTotalBytes: -5,
      }),
    ], 10_000)
    const byId = Object.fromEntries(normalized.map(item => [item.handoffId, item]))

    expect(byId['valid-id']).toMatchObject({
      sessionId: 'sess-1',
      sourceStartedAt: '2026-10-29T00:00:00.000Z',
      sourceUrlDigest: 'a'.repeat(64),
      sourceFilename: 'C:\\Downloads\\movie.mp4',
      sourceTotalBytes: 4096,
    })
    expect(byId['plaintext-rejected'].sourceUrlDigest).toBeUndefined()
    expect(byId['plaintext-rejected'].sourceTotalBytes).toBeUndefined()
  })
})

describe('follow-up download identity matching across browser restarts (CR-P1-2)', () => {
  const digestA = '1'.repeat(64)
  const digestB = '2'.repeat(64)

  it('requires both startTime and URL digest for stable cross-session identity', () => {
    expect(hasStableFollowUpIdentity({ sourceStartedAt: '2026-10-29T00:00:00.000Z', sourceUrlDigest: digestA })).toBe(true)
    expect(hasStableFollowUpIdentity({ sourceStartedAt: '2026-10-29T00:00:00.000Z' })).toBe(false)
    expect(hasStableFollowUpIdentity({ sourceUrlDigest: digestA })).toBe(false)
    expect(hasStableFollowUpIdentity({})).toBe(false)
  })

  it('fails closed on legacy identity-less records across restart while matching same-session records', () => {
    const legacy = followUp({ downloadId: 42, phase: 'cleanup' })
    const candidates = [{ id: 42, startTime: '2026-10-29T00:00:00.000Z', urlDigest: digestA }]

    expect(selectFollowUpDownloadCandidate(legacy, candidates, false)).toEqual({
      kind: 'unmatched',
      reason: 'missing-identity',
    })
    expect(selectFollowUpDownloadCandidate(legacy, candidates, true)).toEqual({
      kind: 'matched',
      candidate: candidates[0],
      rebound: false,
    })
  })

  it('rejects a reused numeric downloadId belonging to an unrelated completed file and rebinds unique remapped matches', () => {
    const record = followUp({
      downloadId: 42,
      phase: 'cleanup',
      sessionId: 'old-session',
      sourceStartedAt: '2026-10-29T00:00:00.000Z',
      sourceUrlDigest: digestA,
      sourceFilename: 'C:\\Downloads\\archive.zip',
      sourceTotalBytes: 2048,
    })
    const unrelatedReused = {
      id: 42,
      startTime: '2026-10-28T12:00:00.000Z',
      urlDigest: digestB,
      filename: 'C:\\Downloads\\tax-return.pdf',
      totalBytes: 99999,
    }
    const sameUrlDifferentDay = {
      id: 42,
      startTime: '2026-10-27T00:00:00.000Z',
      urlDigest: digestA,
      filename: 'C:\\Downloads\\archive.zip',
      totalBytes: 2048,
    }
    const remappedOriginal = {
      id: 7,
      startTime: '2026-10-29T00:00:00.000Z',
      urlDigest: digestA,
      filename: 'C:\\Downloads\\archive.zip',
      totalBytes: 2048,
    }

    expect(selectFollowUpDownloadCandidate(record, [unrelatedReused], false)).toEqual({
      kind: 'unmatched',
      reason: 'not-found',
    })
    expect(selectFollowUpDownloadCandidate(record, [sameUrlDifferentDay], false)).toEqual({
      kind: 'unmatched',
      reason: 'not-found',
    })
    expect(selectFollowUpDownloadCandidate(record, [unrelatedReused], true)).toEqual({
      kind: 'unmatched',
      reason: 'mismatch',
    })
    expect(selectFollowUpDownloadCandidate(record, [unrelatedReused, remappedOriginal], false)).toEqual({
      kind: 'matched',
      candidate: remappedOriginal,
      rebound: true,
    })
    expect(selectFollowUpDownloadCandidate(record, [remappedOriginal, { ...remappedOriginal, id: 8 }], false)).toEqual({
      kind: 'unmatched',
      reason: 'ambiguous',
    })
  })

  it('preserves identity fields through keep-paused and resolution-to-readiness steps', () => {
    const record = followUp({
      phase: 'resolution',
      sessionId: 'sess-live',
      sourceStartedAt: '2026-10-29T00:00:00.000Z',
      sourceUrlDigest: digestA,
      sourceFilename: 'C:\\Downloads\\clip.mp4',
      sourceTotalBytes: 8192,
    })
    expect(matchesFollowUpDownloadIdentity(record, {
      startTime: '2026-10-29T00:00:00.000Z',
      urlDigest: digestA,
      filename: 'C:\\Downloads\\clip.mp4',
      fileSize: 8192,
    })).toBe(true)

    const stepped = stepPausedHandoffFollowUp(record, { status: 'accepted' }, 20_000, 60_000)
    expect(stepped).toEqual({
      kind: 'keep-paused',
      followUp: expect.objectContaining({
        phase: 'readiness',
        sessionId: 'sess-live',
        sourceStartedAt: '2026-10-29T00:00:00.000Z',
        sourceUrlDigest: digestA,
        sourceFilename: 'C:\\Downloads\\clip.mp4',
        sourceTotalBytes: 8192,
      }),
    })
  })
})
