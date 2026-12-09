import { removeRawQueryParameters } from './urlQuery'
import { isMediaResponseStatus } from './manifestSniff'
import { sameSiteVideoIdentity } from './siteManifest'

export interface HeaderLike {
  name?: string
  value?: string
}

export interface RequestBodyLike {
  formData?: Record<string, string[]>
  raw?: Array<{ bytes?: ArrayBufferLike | Uint8Array }>
}

export interface RequestDetailsLike {
  requestId: string
  url: string
  tabId: number
  frameId?: number
  type?: string
  method?: string
  initiator?: string
  documentUrl?: string
  timeStamp?: number
  requestHeaders?: HeaderLike[]
  requestBody?: RequestBodyLike
  responseHeaders?: HeaderLike[]
  statusCode?: number
  redirectUrl?: string
}

export interface RequestChain {
  requestId: string
  tabId: number
  frameId: number
  type: string
  method: string
  initialUrl: string
  finalUrl: string
  urls: string[]
  pageUrl: string
  requestHeaders: Record<string, string>
  /** Base64 body held in memory only; it is never written to extension storage. */
  requestBody: string
  responseHeaders: Record<string, string>
  statusCode: number
  startedAt: number
  updatedAt: number
  /**
   * Browser cancellation/pause can terminate the network request just before
   * downloads.onCreated runs. Keep that exact request identity briefly so the
   * item can still be matched without borrowing another tab's headers.
   */
  failedAt?: number
}

const MAX_REPLAY_BODY_BYTES = 128 * 1024
const MAX_FORM_FIELDS = 128
const MAX_FORM_VALUES_PER_FIELD = 128
const MAX_REQUEST_HEADERS = 64
const MAX_HEADER_NAME_LENGTH = 256
const MAX_HEADER_VALUE_LENGTH = 16 * 1024
const MAX_REQUEST_HEADER_BYTES = 32 * 1024
const REPLAYABLE_POST_CONTENT_TYPES = new Set([
  'application/json',
  'application/x-www-form-urlencoded',
])
// Field names that hold a password or another secret the user typed. A body
// carrying one is never kept, not even in worker memory.
const SECRET_FIELD_NAME = /pass(?:word|wd|phrase|code)|pwd|secret|cvv|cvc|security[_-]?code|card[_-]?number|(?:^|[^a-z])(?:pass|pin|otp|totp|ssn)(?:[^a-z]|$)/i
const GET_BROWSER_CACHE_VALIDATORS = new Set([
  'if-none-match',
  'if-modified-since',
  'if-range',
])
const CROSS_ORIGIN_REDIRECT_CONTEXT_HEADERS = new Set(['referer', 'origin', 'user-agent'])
const ADAPTIVE_MANIFEST_PATH = /\.(?:m3u8?|mpd)$/i
const VOLATILE_MEDIA_QUERY = /^(?:token|auth|authorization|signature|sig|expires?|expiry|policy|key-pair-id|hdnea|hmac|jwt|session|sessionid|access[_-]?key|x-amz-.+)$/i
const LL_HLS_RELOAD_QUERY = new Set(['_hls_msn', '_hls_part', '_hls_skip'])

function canonicalLlHlsUrl(url: string): string {
  const clean = url.split('#', 1)[0]
  return removeRawQueryParameters(clean, LL_HLS_RELOAD_QUERY)
}

export interface DownloadLike {
  url: string
  finalUrl?: string
  referrer?: string
  tabId?: number
  frameId?: number
  requestId?: string
  responseIdentity?: Record<string, string>
}

const RESPONSE_IDENTITY_HEADERS = ['date', 'content-type', 'content-length', 'content-range', 'etag', 'last-modified']

/** Non-secret response metadata links page-read bodies to observed requests. */
export function responseIdentity(getHeader: (name: string) => string | null | undefined): Record<string, string> {
  const identity: Record<string, string> = {}
  for (const name of RESPONSE_IDENTITY_HEADERS) {
    const value = String(getHeader(name) || '').trim()
    if (value && value.length <= 1024) identity[name] = value
  }
  return identity
}

function headers(values: HeaderLike[] | undefined): Record<string, string> {
  const result: Record<string, string> = {}
  let totalBytes = 0
  for (const header of (values || []).slice(0, MAX_REQUEST_HEADERS)) {
    const name = String(header.name || '').trim().toLowerCase().slice(0, MAX_HEADER_NAME_LENGTH)
    if (!name || header.value === undefined || /[\r\n]/.test(name)) continue
    const value = String(header.value).replace(/[\r\n]/g, '').slice(0, MAX_HEADER_VALUE_LENGTH)
    const bytes = name.length + value.length
    if (totalBytes + bytes > MAX_REQUEST_HEADER_BYTES) break
    totalBytes += bytes
    result[name] = value
  }
  return result
}

function base64(bytes: Uint8Array): string {
  let binary = ''
  for (let offset = 0; offset < bytes.length; offset += 0x4000) {
    const chunk = bytes.subarray(offset, Math.min(bytes.length, offset + 0x4000))
    for (const value of chunk) binary += String.fromCharCode(value)
  }
  return btoa(binary)
}

function hasSecretFieldName(names: Iterable<string>): boolean {
  for (const name of names) if (SECRET_FIELD_NAME.test(name)) return true
  return false
}

function jsonKeys(value: unknown, keys: string[] = [], depth = 0): string[] {
  if (depth > 16 || !value || typeof value !== 'object') return keys
  for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
    keys.push(key)
    jsonKeys(child, keys, depth + 1)
  }
  return keys
}

/** True when a raw body, read as JSON or a urlencoded form, names a secret field. */
function rawBodyHasSecretField(bytes: Uint8Array): boolean {
  const text = new TextDecoder().decode(bytes)
  try {
    return hasSecretFieldName(jsonKeys(JSON.parse(text)))
  } catch {}
  return hasSecretFieldName(new URLSearchParams(text).keys())
}

/**
 * Keep a small exact request payload in the worker only. Every raw part must
 * expose its bytes; file references and multipart reconstruction are excluded.
 * A body that names a password-like field is dropped entirely.
 */
export function captureReplayableRequestBody(body?: RequestBodyLike): string {
  if (!body) return ''
  const raw = body.raw || []
  if (raw.length) {
    let totalBytes = 0
    for (const part of raw) {
      if (!part.bytes) return ''
      const length = part.bytes.byteLength
      if (!Number.isSafeInteger(length) || length < 0 || length > MAX_REPLAY_BODY_BYTES - totalBytes) return ''
      totalBytes += length
    }
    if (!totalBytes) return ''
    const bytes = new Uint8Array(totalBytes)
    let offset = 0
    for (const part of raw) {
      const chunk = part.bytes instanceof Uint8Array ? part.bytes : new Uint8Array(part.bytes!)
      bytes.set(chunk, offset)
      offset += chunk.byteLength
    }
    return rawBodyHasSecretField(bytes) ? '' : base64(bytes)
  }
  if (!body.formData) return ''
  const entries = Object.entries(body.formData)
  if (entries.length > MAX_FORM_FIELDS || hasSecretFieldName(entries.map(([name]) => name))) return ''
  const params = new URLSearchParams()
  let totalChars = 0
  for (const [name, values] of entries) {
    if (!Array.isArray(values) || values.length > MAX_FORM_VALUES_PER_FIELD) return ''
    if (name.length > MAX_HEADER_NAME_LENGTH) return ''
    for (const value of values) {
      const stringValue = String(value)
      totalChars += name.length + stringValue.length
      if (totalChars > MAX_REPLAY_BODY_BYTES * 2) return ''
      params.append(name, stringValue)
    }
  }
  const bytes = new TextEncoder().encode(params.toString())
  return bytes.length && bytes.length <= MAX_REPLAY_BODY_BYTES ? base64(bytes) : ''
}

export function replayablePostRequest(chain: RequestChain | undefined): {
  request_method?: 'POST'
  request_body?: string
} {
  const contentType = requestHeader(chain, 'content-type').split(';', 1)[0].trim().toLowerCase()
  if (
    chain?.method.toUpperCase() !== 'POST'
    || !chain.requestBody
    || !REPLAYABLE_POST_CONTENT_TYPES.has(contentType)
  ) return {}
  return { request_method: 'POST', request_body: chain.requestBody }
}

function normalized(value: string): string {
  try {
    // LL-HLS cursors identify one poll, not one stream. Preserve every raw
    // byte of the surrounding signed query while removing only those fields.
    const canonical = removeRawQueryParameters(
      value,
      new Set(['_hls_msn', '_hls_part', '_hls_skip']),
    )
    const hashAt = canonical.indexOf('#')
    return hashAt >= 0 ? canonical.slice(0, hashAt) : canonical
  } catch {
    return value.split('#', 1)[0]
  }
}

function mediaRequestKey(value: string): string {
  const canonical = normalized(value)
  try {
    const url = new URL(canonical)
    const names = new Set([...url.searchParams.keys()].map(key => key.toLowerCase()))
    const terseSignature = names.has('s') && names.has('e')
    const hasVolatileCredential = [...url.searchParams.keys()].some(key => VOLATILE_MEDIA_QUERY.test(key))
    // Signed MP4/archive URLs rotate exactly like adaptive manifests. Keep
    // meaningful selectors (quality, language, asset id) but ignore only known
    // credential fields so a Performance-observed URL can be rebound to the
    // browser's latest successful request and headers.
    if (!ADAPTIVE_MANIFEST_PATH.test(url.pathname) && !terseSignature && !hasVolatileCredential) return canonical
    for (const key of [...url.searchParams.keys()]) {
      if (VOLATILE_MEDIA_QUERY.test(key) || (terseSignature && ['s', 'e', '_t'].includes(key.toLowerCase()))) {
        url.searchParams.delete(key)
      }
    }
    url.searchParams.sort()
    return url.href
  } catch {
    return canonical
  }
}

function appendUrl(values: string[], value: string | undefined): string[] {
  if (!value) return values
  const key = normalized(value)
  if (values.some(item => normalized(item) === key)) return values
  // Keep the gateway and recent hops even if a browser reports a redirect loop.
  return [...(values.length >= 32 ? [values[0], ...values.slice(-30)] : values), value]
}

export function httpOrigin(value: string): string {
  try {
    const url = new URL(value)
    return url.protocol === 'http:' || url.protocol === 'https:' ? url.origin : ''
  } catch {
    return ''
  }
}

export class RequestChainStore {
  private readonly chains = new Map<string, RequestChain>()
  private readonly finished = new WeakSet<RequestChain>()

  constructor(private readonly maxEntries = 1_500) {}

  observeRequest(details: RequestDetailsLike): RequestChain {
    const now = details.timeStamp || Date.now()
    const cached = this.chains.get(details.requestId)
    // observeRedirect moves finalUrl to the expected next hop. An unrelated
    // URL or browsing context must establish its own headers and POST body.
    const previous = cached && !this.finished.has(cached) && !cached.failedAt
      && cached.tabId === details.tabId && cached.finalUrl === details.url
      && (details.frameId === undefined || cached.frameId < 0 || cached.frameId === details.frameId)
      ? cached : undefined
    const urls = appendUrl(previous?.urls || [], details.url)
    const method = details.method || previous?.method || 'GET'
    const capturedHeaders = headers(details.requestHeaders)
    if (method.toUpperCase() === 'GET') {
      // These validators refer to an entity in the browser HTTP cache. The
      // desktop Core owns a separate transfer/cache and cannot satisfy a 304
      // or If-Range response using that browser entity. Strip only GET cache
      // validators; POST application preconditions such as If-None-Match: *
      // remain part of the exact browser request semantics.
      for (const name of GET_BROWSER_CACHE_VALIDATORS) delete capturedHeaders[name]
    }
    const capturedBody = captureReplayableRequestBody(details.requestBody)
    const chain: RequestChain = {
      requestId: details.requestId,
      tabId: details.tabId,
      frameId: details.frameId ?? previous?.frameId ?? -1,
      type: details.type || previous?.type || '',
      method,
      initialUrl: previous?.initialUrl || details.url,
      finalUrl: details.url,
      urls,
      pageUrl: details.documentUrl || previous?.pageUrl || details.initiator || '',
      // onBeforeRequest and onSendHeaders arrive separately. Preserve the
      // other listener's data only when this event did not include that field;
      // an explicitly empty header/body capture is authoritative and must be
      // able to clear identity removed by the browser on a redirect.
      requestHeaders: details.requestHeaders !== undefined
        ? capturedHeaders
        : previous?.requestHeaders || {},
      requestBody: details.requestBody !== undefined
        ? capturedBody
        : previous?.requestBody || '',
      responseHeaders: previous?.responseHeaders || {},
      statusCode: previous?.statusCode || 0,
      startedAt: previous?.startedAt || now,
      updatedAt: now,
      failedAt: 0,
    }
    this.chains.set(details.requestId, chain)
    this.trim()
    return chain
  }

  /** Drops the captured request headers and body of every chain `keep` rejects. */
  forgetCaptured(keep: (chain: RequestChain) => boolean): void {
    for (const chain of this.chains.values()) {
      if (keep(chain)) continue
      chain.requestHeaders = {}
      chain.requestBody = ''
    }
  }

  observeRedirect(details: RequestDetailsLike): RequestChain {
    const chain = this.observeRequest(details)
    chain.urls = appendUrl(chain.urls, details.redirectUrl)
    if (details.redirectUrl) {
      // Chromium keeps the same request id across redirects. Once finalUrl is
      // moved to the target, the previous response no longer proves anything
      // about that target. A cross-origin target may keep browser context such
      // as Referer/Origin/UA, but it must never inherit Authorization, custom
      // bearer headers or a POST body from the source hop before its own
      // request events confirm those values.
      const sourceOrigin = httpOrigin(details.url)
      const targetOrigin = httpOrigin(details.redirectUrl)
      if (!sourceOrigin || !targetOrigin || sourceOrigin !== targetOrigin) {
        chain.requestHeaders = Object.fromEntries(
          Object.entries(chain.requestHeaders)
            .filter(([name]) => CROSS_ORIGIN_REDIRECT_CONTEXT_HEADERS.has(name)),
        )
      }
      chain.finalUrl = details.redirectUrl
      chain.requestBody = ''
      chain.responseHeaders = {}
      chain.statusCode = 0
    } else {
      if (details.responseHeaders) chain.responseHeaders = headers(details.responseHeaders)
      chain.statusCode = details.statusCode || chain.statusCode
    }
    return chain
  }

  observeResponse(details: RequestDetailsLike): RequestChain {
    const chain = this.observeRequest(details)
    chain.finalUrl = details.url
    chain.urls = appendUrl(chain.urls, details.url)
    chain.responseHeaders = headers(details.responseHeaders)
    chain.statusCode = details.statusCode || 0
    return chain
  }

  find(
    download: DownloadLike,
    now = Date.now(),
    preferredTabId?: number,
    successfulOnly = false,
    match: 'media' | 'exact' = 'media',
  ): RequestChain | undefined {
    const resolved = this.resolve(download, now, preferredTabId, successfulOnly, match)
    return resolved.kind === 'found' ? resolved.chain : undefined
  }

  resolve(
    download: DownloadLike,
    now = Date.now(),
    preferredTabId?: number,
    successfulOnly = false,
    match: 'media' | 'exact' = 'media',
  ): { kind: 'found', chain: RequestChain } | { kind: 'ambiguous' } | { kind: 'none' } {
    this.cleanup(now)
    const identity = responseIdentity(name => download.responseIdentity?.[name])
    const identityEntries = Object.entries(identity)
    const hasResponseIdentity = identityEntries.length > 0
    if (download.requestId || hasResponseIdentity) match = 'exact'
    // Media panels can refresh signed URLs; a browser DownloadItem must keep
    // the exact request it owns. Its final URL also disambiguates shared
    // gateways that redirect successive downloads to different files.
    // For responseIdentity lookups without an explicit DownloadItem/requestId,
    // strip LL-HLS reload params (_hls_msn/_hls_part/_hls_skip) so canonical
    // HLS URLs still match their live reload chain.
    const key = match === 'exact'
      ? (hasResponseIdentity && !download.requestId && !download.finalUrl
        ? canonicalLlHlsUrl
        : (url: string) => url.split('#', 1)[0])
      : mediaRequestKey
    const candidates = (match === 'exact' && download.finalUrl
      ? [download.finalUrl]
      : [download.url, download.finalUrl])
      .filter((value): value is string => Boolean(value))
      .map(key)
    const referrer = download.referrer ? normalized(download.referrer) : ''
    const tabId = preferredTabId ?? (typeof download.tabId === 'number' && Number.isInteger(download.tabId) && download.tabId >= 0 ? download.tabId : undefined)
    const frameId = typeof download.frameId === 'number' && Number.isInteger(download.frameId) && download.frameId >= 0 ? download.frameId : undefined
    const exactChain = download.requestId ? this.chains.get(download.requestId) : undefined
    let matches = (download.requestId ? (exactChain ? [exactChain] : []) : [...this.chains.values()])
      .filter(chain => (match === 'exact' && download.finalUrl ? [chain.finalUrl] : chain.urls)
        .some(url => candidates.includes(key(url))))
      .filter(chain => !successfulOnly || (chain.statusCode >= 200 && chain.statusCode < 400))
      .filter(chain => tabId === undefined || chain.tabId === tabId)
      .filter(chain => tabId === undefined || frameId === undefined || chain.frameId === frameId)
      .filter(chain => identityEntries.every(([name, value]) => chain.responseHeaders[name]?.trim() === value))
    if (referrer) {
      const pageMatches = matches.filter(chain => normalized(chain.pageUrl) === referrer)
      if (pageMatches.length) matches = pageMatches
    }
    // 相同地址不代表相同登录身份；缺少来源证据时不能选另一标签页的最新请求。
    const first = matches[0]
    if (!first) return { kind: 'none' }
    if (matches.some(chain => chain.tabId !== first.tabId || chain.frameId !== first.frameId)) return { kind: 'ambiguous' }
    // Identical URL/metadata cannot identify two concurrent authenticated
    // responses. Keep the body unresolved instead of borrowing newer headers.
    if (match === 'exact' && !download.requestId && matches.length > 1) {
      const requestIdentity = (chain: RequestChain) => JSON.stringify([
        key(chain.finalUrl), chain.method, chain.requestBody, Object.entries(chain.requestHeaders).sort(([left], [right]) => left.localeCompare(right)),
      ])
      const identity = requestIdentity(first)
      if (matches.some(chain => requestIdentity(chain) !== identity)) return { kind: 'ambiguous' }
    }
    const chain = matches.length === 1 ? first : matches.sort((left, right) => right.updatedAt - left.updatedAt)[0]
    return { kind: 'found', chain }
  }

  contextsForPage(
    tabId: number,
    pageUrl: string,
    now = Date.now(),
    limit = 32,
    frameId?: number,
    chainPageUrl?: string,
  ): RequestChain[] {
    this.cleanup(now)
    const page = normalized(pageUrl)
    const pageOrigin = httpOrigin(pageUrl)
    const framePage = chainPageUrl ? normalized(chainPageUrl) : ''
    const frameOrigin = chainPageUrl ? httpOrigin(chainPageUrl) : ''
    const matchesTarget = (candidateUrl: string, target: string, targetOrigin: string): boolean => {
      if (!target) return false
      const norm = normalized(candidateUrl)
      if (!norm) return false
      if (norm === target || sameSiteVideoIdentity(norm, target)) return true
      // Chromium webRequest provides origin-only `initiator` (no path) and
      // `strict-origin-when-cross-origin` sends origin-only `Referer: https://host/`.
      const origin = httpOrigin(candidateUrl)
      if (!origin || origin !== targetOrigin) return false
      try {
        const parsed = new URL(candidateUrl)
        return (parsed.pathname === '' || parsed.pathname === '/') && !parsed.search
      } catch {
        return false
      }
    }
    const supportedTypes = new Set(['xmlhttprequest', 'media', 'other'])
    const selected = new Map<string, RequestChain>()
    const candidates = [...this.chains.values()]
      .filter(chain => chain.tabId === tabId && supportedTypes.has(chain.type))
      .filter(chain => frameId === undefined || frameId < 0 || chain.frameId === frameId)
      .filter(chain => isMediaResponseStatus(chain.statusCode) || (chain.statusCode === 0 && !chain.failedAt))
      .filter(chain => {
        if (!page && !framePage) return true
        const referer = chain.requestHeaders.referer || ''
        return matchesTarget(chain.pageUrl, page, pageOrigin)
          || matchesTarget(referer, page, pageOrigin)
          || (Boolean(framePage) && (
            matchesTarget(chain.pageUrl, framePage, frameOrigin)
            || matchesTarget(referer, framePage, frameOrigin)
          ))
      })
      // A pending retry must not replace a confirmed track/key identity. Its
      // captured headers remain a fallback for URLs with no response yet.
      .sort((left, right) => Number(isMediaResponseStatus(right.statusCode)) - Number(isMediaResponseStatus(left.statusCode))
        || right.updatedAt - left.updatedAt)
    for (const chain of candidates) {
      const origin = httpOrigin(chain.finalUrl)
      if (!origin) continue
      // Tracks and keys can share a directory (or pathname) but use different
      // credentials. Retain the latest confirmed identity per exact URL under
      // the existing bound, using pending headers only as a fallback.
      const scope = chain.finalUrl.split('#', 1)[0]
      if (selected.has(scope)) continue
      selected.set(scope, chain)
      if (selected.size >= limit) break
    }
    return [...selected.values()]
  }

  /**
   * Return the browser request that established the source page itself.
   * Resource probes often have no headers of their own (Performance/fetch
   * observation), but the page navigation always carries the identity a site
   * expects: UA, Referer/Origin policy and first-party cookies.
   */
  pageContext(tabId: number, pageUrl: string, now = Date.now()): RequestChain | undefined {
    this.cleanup(now)
    const page = normalized(pageUrl)
    return [...this.chains.values()]
      .filter(chain => chain.tabId === tabId)
      .filter(chain => ['main_frame', 'sub_frame', 'xmlhttprequest'].includes(chain.type))
      .filter(chain => {
        if (!page) return false
        const finalNorm = normalized(chain.finalUrl)
        return finalNorm === page || sameSiteVideoIdentity(finalNorm, page)
      })
      .sort((left, right) => right.updatedAt - left.updatedAt)[0]
  }

  finish(requestId: string, now = Date.now()): void {
    const chain = this.chains.get(requestId)
    if (chain) {
      chain.updatedAt = now
      this.finished.add(chain)
    }
  }

  fail(requestId: string, now = Date.now()): void {
    const chain = this.chains.get(requestId)
    if (!chain) return
    // Chrome/Edge may report ERR_ABORTED when a just-created DownloadItem is
    // paused by the takeover path. Deleting the chain here races onCreated and
    // loses the final URL, tab and authenticated headers.
    chain.failedAt = now
    chain.updatedAt = now
  }

  clearTab(tabId: number, preservePostDownloads = false): void {
    for (const [requestId, chain] of this.chains) {
      if (chain.tabId !== tabId) continue
      if (preservePostDownloads && chain.method.toUpperCase() === 'POST') {
        // 导航事件可能先于 downloads.onCreated。只保留 POST 身份供已下载文件导入，
        // 清掉旧页面重放上下文，不能把认证头或请求体带到下一页面。
        chain.requestHeaders = {}
        chain.requestBody = ''
        chain.responseHeaders = {}
      } else {
        this.chains.delete(requestId)
      }
    }
  }

  private trim(): void {
    if (this.chains.size <= this.maxEntries) return
    // Evict a batch rather than sorting the whole map for every subsequent
    // HLS segment. The newest 80% remains available for delayed user clicks.
    const target = Math.max(1, Math.floor(this.maxEntries * 0.8))
    const remove = this.chains.size - target
    const oldest = [...this.chains.values()]
      .sort((left, right) => left.updatedAt - right.updatedAt)
      .slice(0, remove)
    for (const chain of oldest) this.chains.delete(chain.requestId)
  }

  cleanup(now = Date.now(), maxAgeMs = 5 * 60_000): void {
    for (const [requestId, chain] of this.chains) {
      const retention = chain.failedAt ? Math.min(maxAgeMs, 20_000) : maxAgeMs
      if (now - chain.updatedAt > retention) this.chains.delete(requestId)
    }
  }
}

export function responseHeader(chain: RequestChain | undefined, name: string): string {
  return chain?.responseHeaders[name.toLowerCase()] || ''
}

export function requestHeader(chain: RequestChain | undefined, name: string): string {
  return chain?.requestHeaders[name.toLowerCase()] || ''
}
