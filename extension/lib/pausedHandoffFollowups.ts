import { desktopAcceptedHandoff, desktopTaskReadiness, handoffTerminalStatus, type BrowserHandoffPayload } from './takeover'

export const PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY = 'paused-handoff-followups-v1'

/**
 * Initial wall-clock window before an unresolved desktop confirmation is
 * rechecked by the suspension-safe follow-up carrier.
 */
export const PAUSED_HANDOFF_RESOLUTION_MS = 125_000
/** Cadence for re-checking an accepted handoff whose desktop task is still unconfirmed. */
export const PAUSED_FOLLOW_UP_RECHECK_MS = 60_000
export type PausedHandoffFollowUpPhase = 'resolution' | 'readiness' | 'cleanup'

export interface PausedHandoffFollowUp {
  downloadId: number
  handoffId: string
  /** Durable offer key when every receipt was lost; no credentials or URL. */
  clientRequestId?: string
  phase: PausedHandoffFollowUpPhase
  /** Epoch ms when the decision window (resolution) or next re-check (readiness) is due. */
  deadline: number
  createdAt: number
  /** Ephemeral browser-session UUID (storage.session); proves same browser process across SW sleep. */
  sessionId?: string
  /** Stable DownloadItem.startTime captured when parking or scheduling cleanup. */
  sourceStartedAt?: string
  /** Lowercase 64-hex SHA-256 digest of DownloadItem.url; never stores plaintext URL or query secret. */
  sourceUrlDigest?: string
  /** Finalized DownloadItem.filename captured only after state === 'complete'. */
  sourceFilename?: string
  /** Finalized positive DownloadItem.totalBytes/fileSize captured only after state === 'complete'. */
  sourceTotalBytes?: number
  /** Bounded retry count for post-acceptance browser file cleanup. */
  cleanupAttempts?: number
}

export interface FollowUpDownloadCandidate {
  id: number
  startTime?: string
  urlDigest?: string
  filename?: string
  totalBytes?: number
  fileSize?: number
}

export function hasStableFollowUpIdentity(
  record: Pick<PausedHandoffFollowUp, 'sourceStartedAt' | 'sourceUrlDigest'>,
): boolean {
  return Boolean(record.sourceStartedAt && record.sourceUrlDigest)
}

export function matchesFollowUpDownloadIdentity(
  record: Pick<PausedHandoffFollowUp, 'sourceStartedAt' | 'sourceUrlDigest' | 'sourceFilename' | 'sourceTotalBytes'>,
  candidate: Pick<FollowUpDownloadCandidate, 'startTime' | 'urlDigest' | 'filename' | 'totalBytes' | 'fileSize'>,
): boolean {
  if (record.sourceStartedAt && candidate.startTime !== record.sourceStartedAt) return false
  if (record.sourceUrlDigest && candidate.urlDigest !== record.sourceUrlDigest) return false
  if (record.sourceFilename && candidate.filename !== record.sourceFilename) return false
  if (record.sourceTotalBytes !== undefined) {
    const totalBytesMatch = candidate.totalBytes === record.sourceTotalBytes
    const fileSizeMatch = candidate.fileSize === record.sourceTotalBytes
    if (!totalBytesMatch && !fileSizeMatch) return false
  }
  return true
}

export type FollowUpDownloadSelection<T extends FollowUpDownloadCandidate> =
  | { kind: 'matched', candidate: T, rebound: boolean }
  | { kind: 'unmatched', reason: 'missing-identity' | 'not-found' | 'mismatch' | 'ambiguous' }

/**
 * Select the unique browser DownloadItem owned by a follow-up record.
 *
 * Within one browser process session (`sameSession === true`), numeric
 * `downloadId` is stable while any recorded identity fields still verify the
 * snapshot. Across a browser restart (`sameSession === false`), Firefox
 * reassigns numeric download IDs from 0, so a record must carry stable
 * identity (`sourceStartedAt` + `sourceUrlDigest`) and uniquely match one
 * download in history; otherwise fail closed without deleting or mutating
 * any user file.
 */
export function selectFollowUpDownloadCandidate<T extends FollowUpDownloadCandidate>(
  record: PausedHandoffFollowUp,
  candidates: readonly T[],
  sameSession: boolean,
): FollowUpDownloadSelection<T> {
  if (sameSession) {
    const byId = candidates.find(candidate => candidate.id === record.downloadId)
    if (!byId) return { kind: 'unmatched', reason: 'not-found' }
    if (!matchesFollowUpDownloadIdentity(record, byId)) return { kind: 'unmatched', reason: 'mismatch' }
    return { kind: 'matched', candidate: byId, rebound: false }
  }
  if (!hasStableFollowUpIdentity(record)) {
    return { kind: 'unmatched', reason: 'missing-identity' }
  }
  const matched = candidates.filter(candidate => matchesFollowUpDownloadIdentity(record, candidate))
  if (matched.length === 0) return { kind: 'unmatched', reason: 'not-found' }
  if (matched.length > 1) return { kind: 'unmatched', reason: 'ambiguous' }
  return { kind: 'matched', candidate: matched[0], rebound: matched[0].id !== record.downloadId }
}

export interface FollowUpStorageArea {
  get(key: string): Promise<Record<string, unknown>>
  set(items: Record<string, unknown>): Promise<void>
}

function normalizePausedHandoffFollowUp(value: unknown, now: number): PausedHandoffFollowUp | null {
  if (!value || typeof value !== 'object') return null
  const item = value as Record<string, unknown>
  const handoffId = String(item.handoffId || '')
  const clientRequestId = String(item.clientRequestId || '')
  const downloadId = item.downloadId
  if ((!handoffId && !clientRequestId) || typeof downloadId !== 'number' || !Number.isSafeInteger(downloadId) || downloadId < 0) return null
  const phase: PausedHandoffFollowUpPhase = item.phase === 'cleanup' ? 'cleanup'
    : item.phase === 'readiness' ? 'readiness' : 'resolution'
  const deadline = Number(item.deadline)
  const createdAt = Number(item.createdAt)
  const maxFutureWait = phase === 'resolution' ? PAUSED_HANDOFF_RESOLUTION_MS : PAUSED_FOLLOW_UP_RECHECK_MS
  const sessionId = typeof item.sessionId === 'string' && item.sessionId.trim()
    ? item.sessionId.trim().slice(0, 128)
    : ''
  const sourceStartedAt = typeof item.sourceStartedAt === 'string' && item.sourceStartedAt.trim()
    ? item.sourceStartedAt.trim().slice(0, 64)
    : ''
  const rawDigest = typeof item.sourceUrlDigest === 'string' ? item.sourceUrlDigest.trim() : ''
  const sourceUrlDigest = /^[a-f0-9]{64}$/i.test(rawDigest) ? rawDigest.toLowerCase() : ''
  const sourceFilename = typeof item.sourceFilename === 'string' && item.sourceFilename.trim()
    ? item.sourceFilename.trim().slice(0, 1024)
    : ''
  const sourceTotalBytes = typeof item.sourceTotalBytes === 'number'
    && Number.isSafeInteger(item.sourceTotalBytes)
    && item.sourceTotalBytes > 0
    ? item.sourceTotalBytes
    : undefined
  const cleanupAttempts = typeof item.cleanupAttempts === 'number'
    && Number.isSafeInteger(item.cleanupAttempts)
    && item.cleanupAttempts > 0
    ? item.cleanupAttempts
    : undefined
  return {
    downloadId,
    handoffId,
    ...(clientRequestId ? { clientRequestId } : {}),
    phase,
    // Persisted deadlines use wall-clock time. If the OS clock moved backward
    // between worker/browser sessions, an old record can otherwise appear to
    // be hours in the future and leave the browser download paused that long.
    deadline: Number.isFinite(deadline) && deadline > 0
      ? Math.min(deadline, now + maxFutureWait)
      : now,
    createdAt: Number.isFinite(createdAt) && createdAt > 0 ? Math.min(createdAt, now) : now,
    ...(sessionId ? { sessionId } : {}),
    ...(sourceStartedAt ? { sourceStartedAt } : {}),
    ...(sourceUrlDigest ? { sourceUrlDigest } : {}),
    ...(sourceFilename ? { sourceFilename } : {}),
    ...(sourceTotalBytes !== undefined ? { sourceTotalBytes } : {}),
    ...(cleanupAttempts !== undefined ? { cleanupAttempts } : {}),
  }
}

export function normalizePausedHandoffFollowUps(value: unknown, now: number): PausedHandoffFollowUp[] {
  const seen = new Set<string>()
  return (Array.isArray(value) ? value : [])
    .map(item => normalizePausedHandoffFollowUp(item, now))
    .filter((item): item is PausedHandoffFollowUp => {
      if (!item) return false
      const key = item.clientRequestId || item.handoffId
      if (seen.has(key)) return false
      seen.add(key)
      return true
    })
    .sort((left, right) => left.deadline - right.deadline || left.createdAt - right.createdAt)
}

export type PausedFollowUpStep =
  | { kind: 'keep-paused', followUp: PausedHandoffFollowUp }
  | { kind: 'resume-download' }
  | { kind: 'remove-download' }

/**
 * Next lifecycle step for one paused browser download awaiting a desktop
 * handoff. Uncertainty never starts a second transfer: the item stays paused
 * until the desktop confirms success (remove) or failure (resume). A record
 * still waiting for the user's decision transitions to readiness handling in
 * the same step once acceptance is observed.
 */
export function stepPausedHandoffFollowUp(
  followUp: PausedHandoffFollowUp,
  handoff: BrowserHandoffPayload,
  now: number,
  recheckMs: number,
): PausedFollowUpStep {
  if (followUp.clientRequestId) {
    // Only an actual durable receipt transfers ownership. Neither an empty
    // lookup nor a connection error authorizes replaying the browser request.
    if (!handoff.id) return { kind: 'keep-paused', followUp: { ...followUp, deadline: now + recheckMs } }
    return desktopAcceptedHandoff({ ok: true, handoff })
      ? { kind: 'remove-download' } : { kind: 'resume-download' }
  }
  // 已收到桌面持久接收回执，浏览器只负责清掉自己的副本，不再等待用户确认或传输字节。
  if (followUp.phase === 'cleanup') return { kind: 'remove-download' }
  if (followUp.phase === 'resolution') {
    const status = String(handoff.status || '')
    if (!handoffTerminalStatus(status)) {
      // A local deadline cannot prove that the desktop rejected the handoff:
      // the Core may have accepted it while Native Messaging was reconnecting.
      // Resuming here could start a second transfer, so keep ownership parked
      // until Core reports an actual terminal decision.
      return {
        kind: 'keep-paused',
        followUp: now >= followUp.deadline
          ? { ...followUp, deadline: now + recheckMs }
          : followUp,
      }
    }
    if (status !== 'accepted') return { kind: 'resume-download' }
    followUp = { ...followUp, phase: 'readiness', deadline: now + recheckMs }
  }
  const readiness = desktopTaskReadiness(handoff)
  if (readiness === 'safe-to-remove') return { kind: 'remove-download' }
  if (readiness === 'browser-fallback') return { kind: 'resume-download' }
  return { kind: 'keep-paused', followUp: { ...followUp, deadline: now + recheckMs } }
}

/** Persistent queue of paused-download follow-ups that survives MV3 suspension. */
export class PausedHandoffFollowUpStore {
  private followUps: PausedHandoffFollowUp[] = []
  private hydrated = false
  private hydration: Promise<void> | null = null
  private persistence: Promise<void> = Promise.resolve()

  constructor(
    private readonly storage: FollowUpStorageArea,
    private readonly key = PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY,
    private readonly now: () => number = Date.now,
  ) {}

  hydrate(): Promise<void> {
    if (this.hydrated) return Promise.resolve()
    if (this.hydration) return this.hydration
    this.hydration = (async () => {
      const hadLocalFollowUps = this.followUps.length > 0
      try {
        const stored = await this.storage.get(this.key)
        const restored = normalizePausedHandoffFollowUps(stored[this.key], this.now())
        // A previous read may have failed while this live worker collected new
        // ownership records in memory. Keep those newer local records first so
        // stale durable rows cannot replace them when storage becomes readable.
        this.followUps = normalizePausedHandoffFollowUps(
          [...this.followUps, ...restored],
          this.now(),
        )
        this.hydrated = true
        // Once the unknown durable state has finally been read, it is safe to
        // publish the merged list and make any in-memory-only records durable.
        if (hadLocalFollowUps) await this.persist()
      } catch {
        // Do not mark hydration complete and, crucially, do not overwrite an
        // unread durable list with a partial in-memory snapshot. A later alarm
        // or operation can retry the read while the live records stay usable.
      } finally {
        this.hydration = null
      }
    })()
    return this.hydration
  }

  list(): PausedHandoffFollowUp[] {
    return [...this.followUps].sort((left, right) => left.deadline - right.deadline || left.createdAt - right.createdAt)
  }

  async remember(input: Omit<PausedHandoffFollowUp, 'createdAt'> & { createdAt?: number }): Promise<PausedHandoffFollowUp> {
    await this.hydrate()
    const record: PausedHandoffFollowUp = { ...input, createdAt: input.createdAt || this.now() }
    const key = record.clientRequestId || record.handoffId
    this.followUps = [record, ...this.followUps.filter(item => (item.clientRequestId || item.handoffId) !== key)]
      .sort((left, right) => right.createdAt - left.createdAt)
    if (this.hydrated) await this.persist()
    return record
  }

  async drop(handoffId: string): Promise<void> {
    await this.hydrate()
    if (!this.followUps.some(item => (item.clientRequestId || item.handoffId) === handoffId)) return
    this.followUps = this.followUps.filter(item => (item.clientRequestId || item.handoffId) !== handoffId)
    if (this.hydrated) await this.persist()
  }

  private async persist(): Promise<void> {
    const snapshot = this.list()
    const write = this.persistence.then(() => this.storage.set({ [this.key]: snapshot }))
    this.persistence = write.catch(() => undefined)
    try {
      await write
    } catch {
      // The live service worker can still act on in-memory follow-ups.
    }
  }
}
