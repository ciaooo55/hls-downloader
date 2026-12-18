import { matchesDownloadClick, pageIdentity, type DownloadClickIntent } from './resources'
import { DOWNLOAD_CONTROL_WINDOW_MS } from './clickIntent'

export interface IntentStorageArea {
  get(key: string): Promise<Record<string, unknown>>
  set(items: Record<string, unknown>): Promise<void>
}

export interface IntentDownload {
  url: string
  finalUrl?: string
  referrer?: string
  chainUrls?: string[]
  tabId?: number
  frameId?: number
  downloadAttributeOnly?: boolean
}

const RETENTION_MS = 7_000
const MAX_INTENTS = 20

function optionalNumber(value: unknown): number | undefined {
  if (value === undefined || value === null || value === '') return undefined
  const result = Number(value)
  return Number.isInteger(result) && result >= 0 ? result : undefined
}

function freshIntent(intent: Pick<DownloadClickIntent, 'at'>, now: number): boolean {
  const age = now - intent.at
  return Number.isFinite(age) && age >= 0 && age <= RETENTION_MS
}

function intentIdentity(intent: DownloadClickIntent): string {
  return [
    intent.at, intent.href, intent.pageUrl, intent.tabId ?? '', intent.frameId ?? '',
    intent.generic ? 1 : 0, intent.ctrlForce ? 1 : 0, intent.altBypass ? 1 : 0,
  ].join('|')
}

function normalizeIntents(intents: DownloadClickIntent[], now: number): DownloadClickIntent[] {
  const seen = new Set<string>()
  return intents
    .filter(intent => freshIntent(intent, now))
    .sort((left, right) => right.at - left.at)
    .filter(intent => {
      const identity = intentIdentity(intent)
      if (seen.has(identity)) return false
      seen.add(identity)
      return true
    })
    .slice(0, MAX_INTENTS)
}

/** Small persistent queue that survives MV3 service-worker suspension. */
export class ClickIntentStore {
  private intents: DownloadClickIntent[] = []
  private hydrated = false
  private hydration: Promise<void> | null = null
  private persistence: Promise<void> = Promise.resolve()

  constructor(
    private readonly storage: IntentStorageArea,
    private readonly key = 'click-intents',
    private readonly now: () => number = Date.now,
  ) {}

  hydrate(): Promise<void> {
    if (this.hydrated) return Promise.resolve()
    if (this.hydration) return this.hydration
    this.hydration = (async () => {
      const hadLocalIntents = this.intents.length > 0
      try {
        const stored = await this.storage.get(this.key)
        const values: unknown[] = Array.isArray(stored[this.key]) ? stored[this.key] as unknown[] : []
        const now = this.now()
        const restored = values
          .filter((item: unknown): item is Record<string, unknown> => Boolean(item && typeof item === 'object'))
          .map(item => ({
            href: String(item.href || ''),
            pageUrl: String(item.pageUrl || ''),
            altBypass: Boolean(item.altBypass),
            ctrlForce: Boolean(item.ctrlForce),
            generic: Boolean(item.generic),
            tabId: optionalNumber(item.tabId),
            frameId: optionalNumber(item.frameId),
            opensNewTab: Boolean(item.opensNewTab),
            controlHint: Boolean(item.controlHint),
            downloadAttribute: Boolean(item.downloadAttribute),
            filename: String(item.filename || ''),
            at: typeof item.at === 'number' ? item.at : Number.NaN,
          }))
        this.intents = normalizeIntents([...this.intents, ...restored], now)
        this.hydrated = true
        // A failed first read may have left fresh click messages only in this
        // live worker. Once the durable queue is finally known, merge and
        // publish both sides instead of replacing either one.
        if (hadLocalIntents) await this.persist()
      } catch {
        // Keep live click intents usable, but do not mark hydration complete:
        // writing an in-memory-only list here could erase intents persisted by
        // the previous MV3 worker just before suspension. A later operation
        // retries the read before any whole-list write is allowed.
      } finally {
        this.hydration = null
      }
    })()
    return this.hydration
  }

  async remember(intent: DownloadClickIntent): Promise<void> {
    await this.hydrate()
    const normalized: DownloadClickIntent = {
      ...intent,
      tabId: optionalNumber(intent.tabId),
      frameId: optionalNumber(intent.frameId),
    }
    this.intents = normalizeIntents([normalized, ...this.intents], this.now())
    if (this.hydrated) await this.persist()
  }

  async bindDownloadTarget(target: Pick<DownloadClickIntent, 'href' | 'filename' | 'pageUrl' | 'tabId' | 'frameId'>): Promise<void> {
    await this.hydrate()
    if (target.tabId == null || target.frameId == null) return
    const intent = this.intents.find(item => item.tabId === target.tabId && item.frameId === target.frameId)
    // A script can refine one recent trusted download button, never create
    // an intent, change its modifiers, or redirect it to another origin.
    if (!intent?.generic || !intent.controlHint || intent.pageUrl !== target.pageUrl) return
    const age = this.now() - intent.at
    if (age < 0 || age > DOWNLOAD_CONTROL_WINDOW_MS) return
    const url = new URL(target.href)
    if (!/^https?:$/.test(url.protocol) || url.origin !== new URL(intent.pageUrl).origin) return
    Object.assign(intent, { generic: false, href: url.href, filename: target.filename, downloadAttribute: true })
    if (this.hydrated) await this.persist()
  }

  async consume(
    download: IntentDownload,
    options?: { keepAltBypass?: boolean },
  ): Promise<DownloadClickIntent | undefined> {
    await this.hydrate()
    const now = this.now()
    const previousCount = this.intents.length
    this.intents = normalizeIntents(this.intents, now)
    const normalizedDownload: IntentDownload = {
      ...download,
      tabId: optionalNumber(download.tabId),
      frameId: optionalNumber(download.frameId),
    }
    const matches = this.intents.filter(intent => {
      if (!matchesDownloadClick(intent, normalizedDownload, now)) return false
      if (!normalizedDownload.downloadAttributeOnly) return true
      // 跨域 download 属性会被浏览器忽略，不能据此在响应到达前认定为下载。
      try {
        return intent.downloadAttribute === true
          && new URL(intent.href).origin === new URL(intent.pageUrl).origin
          && [download.url, download.finalUrl, ...(download.chainUrls || [])]
            .some(url => url && pageIdentity(url) === pageIdentity(intent.href))
      } catch {
        return false
      }
    })
    const matched = matches[0]
    // 请求链缺少来源时，点击队列也不能按时间猜测另一个标签页或播放器。
    if (!matched || matches.some(intent => intent.tabId !== matched.tabId || intent.frameId !== matched.frameId)) {
      // Waiting for the content-script message is a hot 50 ms poll. Persist
      // only when pruning changed state, never once per miss. If hydration is
      // still unavailable, leave the unknown durable queue untouched.
      if (this.hydrated && this.intents.length !== previousCount) void this.persist()
      return undefined
    }
    if (options?.keepAltBypass && matched.altBypass) {
      if (this.hydrated && this.intents.length !== previousCount) void this.persist()
      return matched
    }
    this.intents.splice(this.intents.indexOf(matched), 1)
    if (this.hydrated) await this.persist()
    return matched
  }

  private async persist(): Promise<void> {
    this.intents = normalizeIntents(this.intents, this.now())
    const snapshot = [...this.intents]
    const write = this.persistence.then(() => this.storage.set({ [this.key]: snapshot }))
    this.persistence = write.catch(() => undefined)
    try {
      await write
    } catch {
      // The live service worker can still consume in-memory intents.
    }
  }
}
