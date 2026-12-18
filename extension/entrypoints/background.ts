import { findEarlyBrowserTakeoverByUrl, validDownloadIdentity, type EarlyBrowserTakeover } from '../lib/takeover'
import { browser } from 'wxt/browser'
import { isCompletedTask, sendStateFromHandoff, sendStatePriority } from '../lib/downloadSendState'
import { downloadSelectionKey, isGenericMediaName, localDownloadIntentUrl } from '../lib/resources'
import { MEDIA_PUSH_COPY, mediaPushRequestId, resolveMediaPushResource, SPLIT_AUDIO_PUSH_ERROR, type MediaPushKind } from '../lib/mediaPush'
import { isSniffCurrentPageCommand, openMediaPanelCommandDispatch, shouldAggregateTabMedia } from '../lib/sniffCommand'
import { NativeBridge, NativeBridgeError, NativeHostError, isDefiniteUnsentNativeError, type NativePortLike } from '../lib/nativeBridge'
import { MAX_EXPORT_BYTES } from '../lib/localExport'
import { boundedConfidence, canonicalMediaUrl, capturedRequestIdentity, classifyDownload, classifyPlaybackSource, classifyResource, compactResources, isConcreteDownloadMime, isPlayableMediaName, isShortLivedMediaSignatureUsable, isSiteHostExcluded, mergeResources, normalizeHost, pageIdentity, pageResourceKey, pruneExpiredResources, replayableRequestHeaders, resourceBelongsToFrame, resourceFingerprint, resourceId, resourceRequestIdentity, shouldTakeover, stripCookieHeaders, stripHeadersForRenderer, suggestedResourceFilename, usesShortLivedMediaSignature, type DownloadClickIntent, type MediaResource } from '../lib/resources'
import { RequestChainStore, replayablePostRequest, requestHeader, responseHeader, responseIdentity, type RequestChain, type DownloadLike } from '../lib/requestChain'
import { browserCleanupAction, canContinueTakeover, canResumeBrowserDownload, desktopAcceptedHandoff, localFileTaskReadiness, handoffTerminalStatus, type BrowserHandoffPayload } from '../lib/takeover'
import {
  PAUSED_FOLLOW_UP_RECHECK_MS,
  PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY,
  PausedHandoffFollowUpStore,
  hasStableFollowUpIdentity,
  matchesFollowUpDownloadIdentity,
  selectFollowUpDownloadCandidate,
  type PausedHandoffFollowUp,
  stepPausedHandoffFollowUp,
} from '../lib/pausedHandoffFollowups'
import { HANDOFF_SUPPRESSION_STORAGE_KEY, isHandoffSuppressed, normalizeHandoffSuppressions, type HandoffSuppression } from '../lib/handoffSuppression'
import { createRecurringAlarm, filenameDeterminationEvent, requestHeaderExtraInfo } from '../lib/browserCapabilities'
import { isSafeInspectionTarget } from '../lib/manifestInspection'
import { inspectHlsResource } from '../lib/hlsInspection'
import { inspectDashResource } from '../lib/dashInspection'
import { isMediaResponseStatus } from '../lib/manifestSniff'
import { contentDispositionFilename } from '../lib/contentDisposition'
import { adaptiveInspectionKey, InspectionCache } from '../lib/inspectionCache'
import { cookieHeaderForUrl, cookieHeadersEquivalent, cookiePermissionAllows, normalizeCookiePermissionHosts, type ReplayCookie } from '../lib/browserCookies'
import { cookieRecordsFor, cookiesFor, tabHasCookiesForUrl } from '../lib/browserCookieAccess'
import { detectBrowserFamily, stableBrowserClientId } from '../lib/browserClient'
import { isEarlyDirectDownloadResponse, type ObservedDownloadResource } from '../lib/directResponse'
import { canAccelerateBrowserDownload, clickIntentPollsForKind, earlyTakeoverRequiresClick, looksSingleUseAuthorizedDownload } from '../lib/fileTakeover'
import { isDirectDownloadLink } from '../lib/directLink'
import { ClickIntentStore } from '../lib/clickIntentStore'
import { TakeoverSettingsSync } from '../lib/takeoverSettingsSync'
import { SessionListStore } from '../lib/sessionListStore'
import { BlobSourceStore, type BlobSourceRecord } from '../lib/blobSourceStore'
import { canHarvestPageLinks, CONTEXT_MENU_IDS, contextMenuCapabilities } from '../lib/contextMenuActions'
import { installSubtitleBackground } from '../lib/subtitleBackground'
import { resolveSubtitleAudioSource } from '../lib/subtitleSettings'
import { classifyEngineConnectionState, errorText, type EngineConnectionState } from '../lib/productCopy'
import { sameSiteVideoIdentity, sitePageVideoId, youtubePageVideoId } from '../lib/siteManifest'

const HOST = 'com.ciaooo55.hls_downloader'
const dynamicContextMenus = browser.contextMenus as typeof browser.contextMenus & {
  onShown?: { addListener: (listener: (info: { linkUrl?: string, srcUrl?: string, mediaType?: string, pageUrl?: string }) => void) => void }
  refresh?: () => Promise<void> | void
}
const CLICK_INTENT_STORAGE_KEY = 'click-intents'
const clickIntentStore = new ClickIntentStore(browser.storage.session, CLICK_INTENT_STORAGE_KEY)
// Images, stylesheets, scripts and fonts can dominate busy pages but cannot
// become a replayable browser download or adaptive media request. Keeping
// them out of the request-chain store avoids copying headers twice for every
// passive asset while preserving navigations, fetch/XHR, media and legacy
// object requests used by real downloads.
const TRACKED_REQUEST_FILTER = {
  urls: ['<all_urls>'],
  types: ['main_frame', 'sub_frame', 'xmlhttprequest', 'media', 'other', 'object'],
} as any
const determinedDownloads = new Map<number, Browser.downloads.DownloadItem>()
const determinationWaiters = new Map<number, (item: Browser.downloads.DownloadItem) => void>()
const LOCAL_DOWNLOADS_KEY = 'local-browser-download-handoffs'
const LOCAL_HANDOFF_RETRY_MS = 5_000
const LOCAL_HANDOFF_MAX_AGE_MS = 15 * 60_000
const MAX_LOCAL_INCOMPLETE_POLLS = 12
const MAX_LOCAL_WAIT_POLLS = 24
const MAX_LOCAL_FAILURE_ATTEMPTS = 5
interface LocalDownloadHandoff {
  tabId?: number
  downloadId: number
  requestId: string
  sourceKey: string
  pageUrl: string
  importUrl?: string
  handoffId?: string
  intent?: DownloadClickIntent
  explicitUserAction?: boolean
  createdAt?: number
  updatedAt?: number
  completedAt?: number
  lastBytesReceived?: number
  retryAt?: number
  pollAttempts?: number
  waitPolls?: number
  failureAttempts?: number
  cleanupAttempts?: number
  sourceStartedAt?: string
  sourceFilename?: string
}
const localDownloadHandoffs = new Map<string, LocalDownloadHandoff>()
let localDownloadsHydration: Promise<void> | undefined
let localDownloadsPass = false
let localDownloadsTimer: ReturnType<typeof setTimeout> | undefined
let localDownloadsWrite: Promise<unknown> = Promise.resolve()

function isPermanentLocalHandoffFailure(value: unknown, explicitUserAction = false): boolean {
  if (value instanceof NativeHostError) {
    return value.code === 'host_missing' || value.code === 'host_forbidden'
  }
  const state = classifyEngineConnectionState(
    value && typeof value === 'object' ? value : { error: errorText(value) },
  )
  if (state === 'host_missing') return true
  if (state === 'user_shutdown') return !explicitUserAction
  return false
}

function isLocalDownloadHandoffExpired(record: LocalDownloadHandoff, now = Date.now()): boolean {
  if ((record.failureAttempts ?? 0) >= MAX_LOCAL_FAILURE_ATTEMPTS) return true
  const anchor = record.completedAt ?? record.updatedAt ?? record.createdAt
  return typeof anchor === 'number' && anchor > 0 && now - anchor >= LOCAL_HANDOFF_MAX_AGE_MS
}

async function hydrateLocalDownloads(): Promise<void> {
  localDownloadsHydration ??= browser.storage.local.get(LOCAL_DOWNLOADS_KEY).then(async data => {
    const stored = data[LOCAL_DOWNLOADS_KEY]
    const now = Date.now()
    let pruned = false
    for (const record of Array.isArray(stored) ? stored as LocalDownloadHandoff[] : []) {
      if (Number.isInteger(record.downloadId) && typeof record.requestId === 'string') {
        if (!Number.isFinite(record.createdAt) || Number(record.createdAt) <= 0) {
          record.createdAt = now
        }
        if (isLocalDownloadHandoffExpired(record, now)) {
          pruned = true
          continue
        }
        if (!record.handoffId) {
          delete record.retryAt
        } else if (record.retryAt) {
          record.retryAt = Math.min(record.retryAt, now + PAUSED_FOLLOW_UP_RECHECK_MS)
        }
        localDownloadHandoffs.set(record.requestId, record)
      }
    }
    if (pruned) await persistLocalDownloads().catch(() => undefined)
  }).catch(error => {
    localDownloadsHydration = undefined
    throw error
  })
  await localDownloadsHydration
}

async function persistLocalDownloads(): Promise<void> {
  const records = [...localDownloadHandoffs.values()]
  localDownloadsWrite = localDownloadsWrite.catch(() => undefined)
    .then(() => browser.storage.local.set({ [LOCAL_DOWNLOADS_KEY]: records }))
  await localDownloadsWrite
}

async function queueLocalBrowserDownload(record: LocalDownloadHandoff): Promise<void> {
  await hydrateLocalDownloads()
  const now = Date.now()
  record.explicitUserAction = Boolean(record.explicitUserAction || record.intent?.ctrlForce)
  record.createdAt ??= now
  const [item] = await browser.downloads.search({ id: record.downloadId })
  record.sourceStartedAt = item?.startTime
  // 浏览器可在接收响应时按 MIME 调整文件名；完成后才固定导入路径。
  record.sourceFilename = item?.state === 'complete' ? item.filename : undefined
  if (item?.state === 'complete') record.completedAt ??= now
  const existing = [...localDownloadHandoffs.values()].find(candidate => candidate.downloadId === record.downloadId
      && (!candidate.sourceStartedAt || !record.sourceStartedAt || candidate.sourceStartedAt === record.sourceStartedAt)
    || candidate.sourceStartedAt && candidate.sourceStartedAt === record.sourceStartedAt
      && candidate.sourceFilename === record.sourceFilename && candidate.sourceKey === record.sourceKey)
  // 重复的浏览器事件必须继续同一份导入，不能丢失已经提交的交接回执。
  if (existing && existing.sourceKey !== record.sourceKey) {
    throw new Error('浏览器下载身份已变化，保留原文件并停止自动导入')
  }
  if (existing) {
    if (record.explicitUserAction) existing.explicitUserAction = true
  } else {
    localDownloadHandoffs.set(record.requestId, record)
  }
  await persistLocalDownloads()
  void continueLocalDownloadHandoffs().catch(error => console.warn('HLS Downloader local file handoff failed', error))
}

async function findLocalBrowserDownload(record: LocalDownloadHandoff): Promise<Browser.downloads.DownloadItem | undefined> {
  const [item] = await browser.downloads.search({ id: record.downloadId })
  const matches = async (candidate: Browser.downloads.DownloadItem) =>
    (!record.sourceStartedAt || candidate.startTime === record.sourceStartedAt)
    && (!record.sourceFilename || candidate.filename === record.sourceFilename)
    && await localDownloadIntentUrl(candidate.url) === record.sourceKey
  if (item && await matches(item)) return item
  // Firefox 的数字下载 ID 不跨浏览器会话持久；仅按稳定属性唯一匹配后重新绑定。
  if (!record.sourceStartedAt) return undefined
  const candidates = []
  for (const candidate of await browser.downloads.search({})) {
    if (await matches(candidate)) candidates.push(candidate)
  }
  if (candidates.length > 1) throw new Error('无法唯一恢复浏览器下载，保留原文件与交接记录')
  if (!candidates.length) return undefined
  record.downloadId = candidates[0].id
  await persistLocalDownloads()
  return candidates[0]
}

interface AcceleratedTakeoverDecision {
  accelerate: boolean
  leaveInBrowser?: boolean
  desktopReady?: boolean
  resourceCookies?: ReplayCookie[]
}

interface PreserveBrowserDownloadResult {
  preserved: boolean
  desktopReady?: boolean
  resourceCookies?: ReplayCookie[]
  resolvedChain?: RequestChain
}

const COOKIE_DOWNGRADED_HOSTS_KEY = 'cookieDowngradedHosts'

async function recordCookieDowngradedHost(targetUrl: string, pageUrl: string): Promise<void> {
  const candidates = normalizeCookiePermissionHosts([pageUrl, targetUrl])
  if (!candidates.length || !browser.storage?.session?.get || !browser.storage?.session?.set) return
  try {
    const stored = await browser.storage.session.get(COOKIE_DOWNGRADED_HOSTS_KEY)
    const existing = normalizeCookiePermissionHosts(stored?.[COOKIE_DOWNGRADED_HOSTS_KEY])
    const next = [...new Set([...candidates, ...existing])].slice(0, 32)
    await browser.storage.session.set({ [COOKIE_DOWNGRADED_HOSTS_KEY]: next })
  } catch {}
}

async function checkAcceleratedDownloadCookies(
  chain: RequestChain,
  resource: Pick<MediaResource, 'url' | 'pageUrl' | 'tabId' | 'frameId'>,
  authorizedCookieHosts: string[],
): Promise<{ ok: boolean, resourceCookies?: ReplayCookie[] }> {
  const targetUrl = chain.finalUrl || resource.url
  const pageUrl = resource.pageUrl || chain.pageUrl || ''
  const tabId = validDownloadIdentity(chain.tabId)
    ? chain.tabId
    : (validDownloadIdentity(resource.tabId) ? resource.tabId : -1)
  const frameId = validDownloadIdentity(chain.frameId)
    ? chain.frameId
    : (validDownloadIdentity(resource.frameId) ? resource.frameId : 0)
  const requestCookie = requestHeader(chain, 'cookie').trim()
  if (!requestCookie) {
    return { ok: true, resourceCookies: [] }
  }
  if (!cookiePermissionAllows(targetUrl, pageUrl, authorizedCookieHosts)) {
    void recordCookieDowngradedHost(targetUrl, pageUrl)
    return { ok: false }
  }
  try {
    const cookies = await cookieRecordsFor((await settings()).authorizedCookieHosts, targetUrl, pageUrl, tabId, frameId, true)
    if (!cookieHeadersEquivalent(cookieHeaderForUrl(cookies, targetUrl), requestCookie)) return { ok: false }
    return { ok: true, resourceCookies: cookies }
  } catch {
    return { ok: false }
  }
}

async function evaluateAcceleratedBrowserDownload(
  resource: Pick<MediaResource, 'kind' | 'url' | 'pageUrl' | 'tabId' | 'frameId'>,
  chain: RequestChain | undefined,
  config: { minimumBytes: number, authorizedCookieHosts: string[] },
  item?: Pick<Browser.downloads.DownloadItem, 'state' | 'totalBytes' | 'fileSize' | 'canResume'>,
  ctrlForce = false,
): Promise<AcceleratedTakeoverDecision> {
  const configuredMin = Number(config.minimumBytes)
  const minThreshold = !ctrlForce && Number.isFinite(configuredMin) && configuredMin > 0 ? configuredMin : 0
  const itemBytes = Math.max(
    0,
    Number(item?.fileSize || 0) > 0
      ? Number(item?.fileSize)
      : Number(item?.totalBytes || 0) > 0
        ? Number(item?.totalBytes)
        : trackedSize(chain),
  )
  if (minThreshold > 0 && itemBytes > 0 && itemBytes < minThreshold) {
    return { accelerate: false, leaveInBrowser: true }
  }
  if (!chain) return { accelerate: false }
  if (!canAccelerateBrowserDownload({
    kind: resource.kind,
    url: chain.finalUrl || resource.url,
    method: chain.method,
    statusCode: chain.statusCode,
    responseHeaders: chain.responseHeaders,
    itemState: item?.state,
    itemTotalBytes: item?.totalBytes,
    itemFileSize: item?.fileSize,
    canResume: item?.canResume,
    minimumBytes: minThreshold,
  })) {
    return { accelerate: false }
  }
  const cookies = await checkAcceleratedDownloadCookies(chain, resource, config.authorizedCookieHosts)
  if (!cookies.ok) {
    return { accelerate: false }
  }
  if (ctrlForce) {
    return { accelerate: true, desktopReady: true, resourceCookies: cookies.resourceCookies }
  }
  if (!await desktopReadyForNewHandoff()) {
    return { accelerate: false, leaveInBrowser: true }
  }
  return { accelerate: true, desktopReady: true, resourceCookies: cookies.resourceCookies }
}

async function preserveBrowserDownload(
  item: Browser.downloads.DownloadItem,
  resource: MediaResource,
  intent?: DownloadClickIntent,
  chain?: RequestChain,
  config?: { minimumBytes: number, authorizedCookieHosts: string[] },
): Promise<PreserveBrowserDownloadResult> {
  if (intent?.altBypass) return { preserved: false }
  // HLS/DASH 下载的是完整媒体，不能用浏览器保存的单个清单替代。
  if (resource.kind !== 'file' && resource.kind !== 'media') return { preserved: false }
  const [current] = await browser.downloads.search({ id: item.id })
  if (!current || current.state === 'interrupted' && current.error === 'USER_CANCELED' && !current.canResume) {
    throw new Error('浏览器下载已取消，不再创建桌面任务')
  }
  const effectiveConfig = config ?? await settings()
  if (!intent?.ctrlForce && effectiveConfig.minimumBytes > 0) {
    const knownBytes = Math.max(
      0,
      current.fileSize > 0
        ? current.fileSize
        : current.totalBytes > 0
          ? current.totalBytes
          : (resource.size && resource.size > 0 ? resource.size : trackedSize(chain)),
    )
    if (knownBytes > 0 && knownBytes < effectiveConfig.minimumBytes) {
      return { preserved: true }
    }
  }
  const resolvedChain = chain ?? (current.state === 'in_progress'
    ? (await resourceRequest(resource, undefined, { browserDownload: item })).chain
    : undefined)
  const accelerated = await evaluateAcceleratedBrowserDownload(
    resource,
    resolvedChain,
    effectiveConfig,
    current,
    Boolean(intent?.ctrlForce),
  )
  if (accelerated.accelerate) {
    return {
      preserved: false,
      desktopReady: accelerated.desktopReady,
      resourceCookies: accelerated.resourceCookies,
      resolvedChain,
    }
  }
  if (accelerated.leaveInBrowser) {
    return { preserved: true }
  }
  const readiness = await desktopHandoffReadiness()
  if (readiness === 'host_missing' || (!intent?.ctrlForce && readiness === 'user_shutdown')) {
    return { preserved: true }
  }
  // 仅对不可重放响应（POST/multipart、no-store 一次性流、已完成本地项或未授权 Cookie 的 GET）让浏览器完成后导入。
  await queueLocalBrowserDownload({
    downloadId: item.id, requestId: `local-file:${crypto.randomUUID()}`,
    sourceKey: await localDownloadIntentUrl(item.url), pageUrl: resource.pageUrl || '', intent,
    tabId: [resource.tabId, intent?.tabId, downloadIdentity(item).tabId].find(id => id != null && id >= 0),
    importUrl: 'data:application/octet-stream,',
  })
  return { preserved: true }
}

async function continueLocalDownloadHandoffs(immediateDownloadId?: number): Promise<void> {
  if (localDownloadsPass) return
  localDownloadsPass = true
  if (localDownloadsTimer) clearTimeout(localDownloadsTimer)
  localDownloadsTimer = undefined
  try {
    await hydrateLocalDownloads()
    for (const record of localDownloadHandoffs.values()) {
      const explicitUserAction = Boolean(record.explicitUserAction || record.intent?.ctrlForce)
      if (isLocalDownloadHandoffExpired(record)) {
        localDownloadHandoffs.delete(record.requestId)
        await persistLocalDownloads()
        continue
      }
      if (immediateDownloadId !== undefined && record.downloadId === immediateDownloadId) {
        delete record.retryAt
      }
      if (record.retryAt && record.retryAt > Date.now()) continue
      try {
        const item = await findLocalBrowserDownload(record)
        if (!item) {
          // 浏览器重启可能不恢复下载历史；已持久交接仍可按原身份查询，不能重发导入。
          const response = await native({ op: 'handoff_status', ...(record.handoffId
            ? { handoff_id: record.handoffId } : { client_request_id: record.requestId }) }, 2_500)
          if (isPermanentLocalHandoffFailure(response, explicitUserAction)) {
            localDownloadHandoffs.delete(record.requestId)
            await persistLocalDownloads()
            continue
          }
          if (!response?.ok) throw new Error('无法确认原文件交接状态')
          record.failureAttempts = 0
          if (response.handoff?.id) {
            record.handoffId = String(response.handoff.id)
            if (localFileTaskReadiness(response.handoff) === 'waiting') {
              record.waitPolls = (record.waitPolls || 0) + 1
              if (isLocalDownloadHandoffExpired(record)) {
                localDownloadHandoffs.delete(record.requestId)
              } else {
                record.retryAt = Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS
              }
              await persistLocalDownloads()
              continue
            }
          } else if (record.handoffId) throw new Error('无法读取浏览器已完成的文件，请重试')
          // 没有浏览器项可证明当前路径仍归其所有，保留源文件，仅结束已确认的跟踪。
          localDownloadHandoffs.delete(record.requestId)
          await persistLocalDownloads()
          continue
        }
        if (item.state === 'interrupted' && (item.error === 'USER_CANCELED' || !item.canResume)) {
          localDownloadHandoffs.delete(record.requestId)
          await persistLocalDownloads()
          continue
        }
        if (item.state !== 'complete' || !item.filename) {
          if (item.state === 'in_progress' && !item.paused && item.bytesReceived > (record.lastBytesReceived ?? 0)) {
            record.lastBytesReceived = item.bytesReceived
            record.updatedAt = Date.now()
          }
          record.pollAttempts = (record.pollAttempts || 0) + 1
          if (isLocalDownloadHandoffExpired(record)) {
            localDownloadHandoffs.delete(record.requestId)
            await persistLocalDownloads()
            continue
          }
          record.retryAt = Date.now() + (
            record.pollAttempts <= MAX_LOCAL_INCOMPLETE_POLLS
              ? LOCAL_HANDOFF_RETRY_MS
              : PAUSED_FOLLOW_UP_RECHECK_MS
          )
          await persistLocalDownloads()
          continue
        }
        record.pollAttempts = 0
        record.completedAt ??= Date.now()
        if (!record.handoffId) {
          const config = await settings()
          const size = Math.max(0, item.fileSize >= 0 ? item.fileSize : item.bytesReceived)
          if (!shouldTakeover({ url: item.url, sourcePageUrl: record.pageUrl, size,
            ...config, ...record.intent, strongEvidence: true, localBrowserDownload: true })
            || (!record.intent?.ctrlForce && isHandoffSuppressed(config.suppressions, record.pageUrl, 'file'))) {
            localDownloadHandoffs.delete(record.requestId)
            await persistLocalDownloads()
            continue
          }
          // data URL 内容可能远超 Native Messaging 限制；文件字节只从已完成的本地文件复制。
          const url = record.importUrl || (item.url.startsWith('data:') ? 'data:application/octet-stream,' : item.url)
          // 登记写盘失败后记录仍可能留在内存；恢复轮询不能绕过持久身份再提交。
          // 先固定完成文件的路径，丢回执后也不能把同 ID 的另一条路径当作原件删除。
          record.sourceFilename = item.filename
          await persistLocalDownloads()
          const response = await native({
            op: 'offer_local_file',
            ...(explicitUserAction ? { explicit_user_action: true } : {}),
            resource: {
              url, local_source_path: item.filename, filename: item.filename.split(/[\\/]/).pop(),
              mime_type: item.mime, size, resource_kind: 'file', source_page_url: record.pageUrl,
              client_request_id: record.requestId, evidence: ['browser_completed_local_file'],
            },
          })
          // Permanent host absence / permission denial / tray shutdown must never queue infinite retries.
          if (isPermanentLocalHandoffFailure(response, explicitUserAction)) {
            localDownloadHandoffs.delete(record.requestId)
            await persistLocalDownloads()
            continue
          }
          // A transient transport failure or empty success envelope is not a rejection:
          // Core may already own the import. Retain the original request ID
          // and source file within a bounded retry budget and TTL.
          const isTransientTransportFailure = Boolean(
            response?.transport_error
            || response?.code === 'core_unreachable'
            || response?.error_code === 'core_unreachable'
            || /^Core (?:pipe|IPC|stream|TCP) /i.test(String(response?.error ?? '')),
          )
          if (isTransientTransportFailure || (response?.ok === true && !response.handoff?.id)) {
            record.failureAttempts = (record.failureAttempts || 0) + 1
            if (isLocalDownloadHandoffExpired(record)) {
              localDownloadHandoffs.delete(record.requestId)
            } else {
              record.retryAt = Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS
            }
            await persistLocalDownloads()
            continue
          }
          if (!desktopAcceptedHandoff(response)) {
            localDownloadHandoffs.delete(record.requestId)
            await persistLocalDownloads()
            continue
          }
          record.handoffId = String(response.handoff.id)
          record.failureAttempts = 0
          delete record.retryAt
          await persistLocalDownloads()
          await trackHandoff(record.handoffId)
        }
        const response = await native({ op: 'handoff_status', handoff_id: record.handoffId }, 2_500)
        if (isPermanentLocalHandoffFailure(response, false)) {
          localDownloadHandoffs.delete(record.requestId)
          await persistLocalDownloads()
          continue
        }
        if (!response?.ok || !response.handoff?.id) {
          record.failureAttempts = (record.failureAttempts || 0) + 1
          if (isLocalDownloadHandoffExpired(record)) {
            localDownloadHandoffs.delete(record.requestId)
          } else {
            record.retryAt = Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS
          }
          await persistLocalDownloads()
          continue
        }
        record.failureAttempts = 0
        const handoff = response.handoff as BrowserHandoffPayload
        const readiness = localFileTaskReadiness(handoff)
        if (readiness === 'waiting') {
          record.waitPolls = (record.waitPolls || 0) + 1
          if (isLocalDownloadHandoffExpired(record)) {
            localDownloadHandoffs.delete(record.requestId)
          } else {
            record.retryAt = Date.now() + (
              record.waitPolls <= 1
                ? 1_000
                : record.waitPolls <= MAX_LOCAL_WAIT_POLLS
                  ? LOCAL_HANDOFF_RETRY_MS
                  : PAUSED_FOLLOW_UP_RECHECK_MS
            )
          }
          await persistLocalDownloads()
          continue
        }
        await rememberHandoffSuppression(handoff.suppression)
        if (readiness === 'safe-to-remove' && !await removeBrowserDownload(item)) {
          record.cleanupAttempts = (record.cleanupAttempts || 0) + 1
          if (record.cleanupAttempts < 6) {
            record.retryAt = Date.now() + LOCAL_HANDOFF_RETRY_MS
            await persistLocalDownloads()
            continue
          }
        }
        localDownloadHandoffs.delete(record.requestId)
        await persistLocalDownloads()
      } catch (error) {
        if (isPermanentLocalHandoffFailure(error, explicitUserAction)) {
          localDownloadHandoffs.delete(record.requestId)
          await persistLocalDownloads().catch(() => undefined)
          continue
        }
        // 状态不明时保留源文件，并在有限重试与存活窗口内以持久 request ID 恢复查询。
        record.failureAttempts = (record.failureAttempts || 0) + 1
        if (isLocalDownloadHandoffExpired(record)) {
          localDownloadHandoffs.delete(record.requestId)
        } else {
          record.retryAt = Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS
        }
        await persistLocalDownloads().catch(() => undefined)
        console.warn('HLS Downloader local file handoff awaits desktop', error)
      }
    }
  } finally {
    localDownloadsPass = false
    if (localDownloadHandoffs.size) {
      const now = Date.now()
      const delay = Math.min(...[...localDownloadHandoffs.values()].map(record => Math.max(1_000, (record.retryAt || now) - now)))
      localDownloadsTimer = setTimeout(() => {
        localDownloadsTimer = undefined
        void continueLocalDownloadHandoffs()
      }, delay)
    }
  }
}
/**
 * Chromium delivers a browser DownloadItem after the response has already
 * been accepted. Prepare request identity and policy at response time, but
 * resolve ownership in onCreated: preserve ordinary response bytes for local
 * import, or pause an adaptive manifest before offering it to the media engine.
 */
const earlyBrowserTakeovers = new Map<string, EarlyBrowserTakeover>()
const activeDownloadOffers = new Map<string, Promise<any>>()
const DIRECT_OFFERS_STORAGE_KEY = 'pending-direct-offers-v1'
const directOfferStore = new SessionListStore<{ key: string, tabId?: number, clientRequestId: string }>(browser.storage.local)

function downloadIdentity(item: Browser.downloads.DownloadItem): { tabId?: number, frameId?: number } {
  // Chrome's DownloadItem type has no tab/frame fields, but some browsers expose
  // them at runtime. URL-only fallback is disabled when tabId is absent.
  const runtimeItem = item as Browser.downloads.DownloadItem & { tabId?: unknown, frameId?: unknown }
  const { tabId, frameId } = runtimeItem
  return {
    ...(validDownloadIdentity(tabId) ? { tabId } : {}),
    ...(validDownloadIdentity(frameId) ? { frameId } : {}),
  }
}
const requestChains = new RequestChainStore()
const blobSources = new BlobSourceStore()
let nativeBridge: NativeBridge | null = null
let takeoverSettingsSync: TakeoverSettingsSync | null = null
const inspectedAdaptive = new InspectionCache()
const resourceSessionStore = new SessionListStore<MediaResource>(browser.storage.session)
const suppressionStore = new SessionListStore<HandoffSuppression>(browser.storage.local)
let browserClientIdPromise: Promise<string> | null = null
const HANDOFF_TRACKER_STORAGE_KEY = 'handoff-tracker-v1'

interface TrackedHandoff {
  id: string
  resourceId: string
  kind?: MediaResource['kind']
  selectionKey?: string
  url?: string
  tabId?: number
  browserRequestId?: string
  status: string
  checkedAt: number
  completedAt?: number
  failures: number
  presentation?: string
  taskStatus?: string
  taskErrorCode?: string
}

const trackedHandoffs = new Map<string, TrackedHandoff>()
const MAX_TRACKED_HANDOFFS = 128
const TRACKED_HANDOFF_RETENTION_MS = 10 * 60_000
let handoffTrackerHydration: Promise<void> | undefined
let handoffTrackerPolling = false
let handoffTrackerTimer: ReturnType<typeof setTimeout> | null = null
let lastDesktopPingAt = 0

// Paused downloads survive browser restarts, so their Core ownership records
// must outlive storage.session as well. The alarm rehydrates this local queue.
const pausedFollowUpStore = new PausedHandoffFollowUpStore({
  get: key => browser.storage.local.get(key),
  set: items => browser.storage.local.set(items),
}, PAUSED_HANDOFF_FOLLOWUPS_STORAGE_KEY)
const BROWSER_SESSION_ID_KEY = 'browser-session-id-v1'
let browserSessionIdPromise: Promise<string> | null = null
const pausedFollowUpsInFlight = new Set<string>()
let pausedFollowUpPass = false
let pausedFollowUpAccelerator: ReturnType<typeof setTimeout> | null = null
const WORKER_ALARM_NAME = 'desktop-heartbeat'
const WORKER_ALARM_PERIOD_MINUTES = 0.5
const BADGE_REFRESH_MINIMUM_MS = 5 * 60_000
let lastBadgeRefreshAt = 0

function currentBrowserSessionId(): Promise<string> {
  browserSessionIdPromise ??= (async () => {
    const createId = () => globalThis.crypto?.randomUUID?.()
      || `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
    try {
      const stored = await browser.storage.session.get(BROWSER_SESSION_ID_KEY)
      const existing = typeof stored?.[BROWSER_SESSION_ID_KEY] === 'string'
        ? stored[BROWSER_SESSION_ID_KEY].trim()
        : ''
      if (existing) return existing
      const created = createId()
      await browser.storage.session.set({ [BROWSER_SESSION_ID_KEY]: created }).catch(() => undefined)
      return created
    } catch {
      return createId()
    }
  })()
  return browserSessionIdPromise
}

async function downloadUrlDigest(url?: string): Promise<string | undefined> {
  const normalized = String(url || '')
  if (!normalized) return undefined
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(normalized))
  return [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, '0')).join('')
}

function completedDownloadStableFields(
  item: Pick<Browser.downloads.DownloadItem, 'state' | 'filename' | 'totalBytes' | 'fileSize'>,
): Pick<PausedHandoffFollowUp, 'sourceFilename' | 'sourceTotalBytes'> {
  if (item.state !== 'complete') return {}
  const sourceFilename = typeof item.filename === 'string' && item.filename.trim()
    ? item.filename.trim()
    : undefined
  const completedBytes = Number.isSafeInteger(item.fileSize) && item.fileSize > 0
    ? item.fileSize
    : Number.isSafeInteger(item.totalBytes) && item.totalBytes > 0
      ? item.totalBytes
      : undefined
  return {
    ...(sourceFilename ? { sourceFilename } : {}),
    ...(completedBytes !== undefined ? { sourceTotalBytes: completedBytes } : {}),
  }
}

async function buildFollowUpDownloadIdentity(
  item: Browser.downloads.DownloadItem,
): Promise<Pick<PausedHandoffFollowUp, 'sessionId' | 'sourceStartedAt' | 'sourceUrlDigest' | 'sourceFilename' | 'sourceTotalBytes'>> {
  let snapshot = item
  if (!snapshot.startTime || !snapshot.url || snapshot.state !== 'complete') {
    try {
      const [current] = await browser.downloads.search({ id: item.id })
      if (
        current
        && (!snapshot.startTime || !current.startTime || current.startTime === snapshot.startTime)
        && (!snapshot.url || !current.url || current.url === snapshot.url)
      ) {
        snapshot = { ...snapshot, ...current }
      }
    } catch {}
  }
  const sessionId = await currentBrowserSessionId()
  const sourceStartedAt = typeof snapshot.startTime === 'string' && snapshot.startTime.trim()
    ? snapshot.startTime.trim()
    : undefined
  const sourceUrlDigest = await downloadUrlDigest(snapshot.url)
  return {
    sessionId,
    ...(sourceStartedAt ? { sourceStartedAt } : {}),
    ...(sourceUrlDigest ? { sourceUrlDigest } : {}),
    ...completedDownloadStableFields(snapshot),
  }
}

async function matchesBrowserDownloadGuard(
  current: Browser.downloads.DownloadItem,
  snapshot: Pick<Browser.downloads.DownloadItem, 'startTime' | 'url'>,
  identityGuard?: Pick<PausedHandoffFollowUp, 'sourceStartedAt' | 'sourceUrlDigest' | 'sourceFilename' | 'sourceTotalBytes'>,
): Promise<boolean> {
  if (snapshot.startTime && current.startTime && current.startTime !== snapshot.startTime) return false
  if (snapshot.url && current.url && current.url !== snapshot.url) return false
  if (!identityGuard) return true
  const urlDigest = identityGuard.sourceUrlDigest ? await downloadUrlDigest(current.url) : undefined
  return matchesFollowUpDownloadIdentity(identityGuard, {
    startTime: typeof current.startTime === 'string' && current.startTime.trim() ? current.startTime.trim() : undefined,
    urlDigest,
    filename: typeof current.filename === 'string' && current.filename.trim() ? current.filename.trim() : undefined,
    totalBytes: current.totalBytes,
    fileSize: current.fileSize,
  })
}

function browserClientId(): Promise<string> {
  browserClientIdPromise ||= stableBrowserClientId(
    browser.storage.local,
    () => globalThis.crypto?.randomUUID?.() || `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`,
  )
  return browserClientIdPromise
}

function extensionIdentity() {
  const navigatorWithBrave = globalThis.navigator as Navigator & { brave?: unknown }
  return {
    version: browser.runtime.getManifest().version,
    browser: detectBrowserFamily(
      browser.runtime.getURL('/'),
      navigatorWithBrave?.userAgent || '',
      Boolean(navigatorWithBrave?.brave),
    ),
  }
}

const SENSITIVE_REPLAY_KEY = /(?:cookie|authorization|token|password|secret|credential|request[_-]?headers)/i

function replayMetadata(value: Record<string, string> | undefined): Record<string, string> {
  return Object.fromEntries(
    Object.entries(value || {})
      .map(([key, raw]) => {
        const normalizedKey = String(key).trim().slice(0, 64)
        let normalizedValue = String(raw || '').trim().slice(0, 512)
        if (/url/i.test(normalizedKey)) {
          try {
            const url = new URL(normalizedValue)
            url.search = ''
            url.hash = ''
            normalizedValue = url.toString()
          } catch {}
        }
        return [normalizedKey, normalizedValue] as const
      })
      .filter(([key, value]) => Boolean(key && value) && !SENSITIVE_REPLAY_KEY.test(key))
      .slice(0, 12),
  )
}

// Request headers and POST bodies are captured only while takeover is on and the
// site is not excluded. webRequest listeners are synchronous, so they read this
// mirror of storage; defaults match settings() until storage answers.
const requestCapture = { enabled: true, excludedHosts: [] as string[] }

function applyRequestCaptureSettings(values: Record<string, unknown>): void {
  if ('enabled' in values) requestCapture.enabled = values.enabled !== false
  if ('excludedHosts' in values) {
    requestCapture.excludedHosts = Array.isArray(values.excludedHosts)
      ? values.excludedHosts.map(value => normalizeHost(String(value || ''))).filter(Boolean)
      : []
  }
  requestChains.forgetCaptured(chain => requestCaptureAllowed([...chain.urls, chain.pageUrl]))
  // 同步清理已写入 storage.session 的受限站点请求头，避免冷启动竞态或动态加入排除列表后残留。
  if (typeof browser.storage.session?.get === 'function') {
    void browser.storage.session.get(null).then(all => {
      if (!all || typeof all !== 'object') return
      for (const [key, value] of Object.entries(all)) {
        if (!key.startsWith('resources:') || !Array.isArray(value)) continue
        const needsScrub = value.some(
          item => item && typeof item === 'object' && 'requestHeaders' in item && item.requestHeaders
            && !requestCaptureAllowed([(item as MediaResource).url, (item as MediaResource).pageUrl]),
        )
        if (!needsScrub) continue
        void resourceSessionStore.update(key, list => list.map(item =>
          item.requestHeaders && !requestCaptureAllowed([item.url, item.pageUrl])
            ? stripHeadersForRenderer(item) as MediaResource
            : item,
        )).catch(() => undefined)
      }
    }).catch(() => undefined)
  }
}

function requestCaptureAllowed(urls: Array<string | undefined>): boolean {
  if (!requestCapture.enabled) return false
  return !urls.some(value => isSiteHostExcluded(normalizeHost(value || ''), requestCapture.excludedHosts))
}

async function settings() {
  const data = await browser.storage.local.get([
    'enabled', 'minimumBytes', 'excludedHosts', 'authorizedCookieHosts',
    HANDOFF_SUPPRESSION_STORAGE_KEY,
  ])
  return {
    enabled: data.enabled !== false,
    minimumBytes: Number(data.minimumBytes ?? 0),
    excludedHosts: Array.isArray(data.excludedHosts)
      ? data.excludedHosts.map(value => normalizeHost(String(value || ''))).filter(Boolean)
      : [],
    authorizedCookieHosts: normalizeCookiePermissionHosts(data.authorizedCookieHosts),
    suppressions: normalizeHandoffSuppressions(data[HANDOFF_SUPPRESSION_STORAGE_KEY]),
  }
}

async function clearTabResources(tabId: number, keep?: string): Promise<void> {
  const values = await browser.storage.session.get(null)
  const prefix = pageResourceKey(tabId)
  const keys = Object.keys(values).filter(key => key !== keep
    && (key === prefix || key.startsWith(`${prefix}:page:`)))
  if (keys.length) await browser.storage.session.remove(keys)
}

const responseFilename = contentDispositionFilename

const observedTabPages = new Map<number, string>()

async function topLevelPageUrl(tabId: number, fallback = ''): Promise<string> {
  if (tabId >= 0) {
    const tabUrl = (await browser.tabs.get(tabId).catch(() => null))?.url || ''
    if (/^https?:\/\//i.test(tabUrl)) {
      // URL events own later updates; an older async lookup must not undo them.
      if (!observedTabPages.has(tabId)) observedTabPages.set(tabId, pageIdentity(tabUrl))
      return tabUrl
    }
  }
  return fallback
}

async function rememberHandoffSuppression(value: unknown, kind?: MediaResource['kind']): Promise<void> {
  // 桌面下载引擎把普通媒体归为 file，把直播清单归为 live。忽略规则按浏览器接管时的分类匹配。
  if (!value || typeof value !== 'object') return
  const rule = normalizeHandoffSuppressions([kind ? { ...value, kind } : value], 1)[0]
  if (!rule) return
  await suppressionStore.update(HANDOFF_SUPPRESSION_STORAGE_KEY, current =>
    normalizeHandoffSuppressions([rule, ...current]))
}

function hydrateHandoffTracker(): Promise<void> {
  // 后台唤醒和弹窗查询可能同时到达，必须等同一次读取完成。
  return handoffTrackerHydration ??= restoreHandoffTracker()
}

async function restoreHandoffTracker(): Promise<void> {
  const stored: Record<string, unknown> = await browser.storage.session
    .get(HANDOFF_TRACKER_STORAGE_KEY)
    .catch(() => ({})) as Record<string, unknown>
  const values = Array.isArray(stored[HANDOFF_TRACKER_STORAGE_KEY]) ? stored[HANDOFF_TRACKER_STORAGE_KEY] : []
  for (const value of values) {
    if (!value || typeof value !== 'object') continue
    const item = value as Partial<TrackedHandoff>
    const id = String(item.id || '')
    if (!id) continue
    trackedHandoffs.set(id, {
      id,
      resourceId: String(item.resourceId || ''),
      kind: item.kind,
      selectionKey: typeof item.selectionKey === 'string' ? item.selectionKey : undefined,
      url: typeof item.url === 'string' ? item.url : undefined,
      tabId: validDownloadIdentity(item.tabId) ? item.tabId : undefined,
      browserRequestId: typeof item.browserRequestId === 'string' ? item.browserRequestId : undefined,
      status: String(item.status || 'pending'),
      checkedAt: Number(item.checkedAt || 0),
      completedAt: item.completedAt,
      failures: Math.max(0, Number(item.failures || 0)),
      presentation: typeof item.presentation === 'string' ? item.presentation : undefined,
      taskStatus: typeof item.taskStatus === 'string' ? item.taskStatus : undefined,
      taskErrorCode: typeof item.taskErrorCode === 'string' ? item.taskErrorCode : undefined,
    })
  }
  pruneTrackedHandoffs()
}

function updateTrackedHandoff(target: TrackedHandoff, handoff: BrowserHandoffPayload): void {
  target.status = String(handoff.status || target.status || 'pending')
  target.checkedAt = Date.now()
  target.failures = 0
  target.presentation = typeof handoff.presentation === 'string' ? handoff.presentation : target.presentation
  if (handoff.task_missing && handoff.task_id && target.status === 'accepted') {
    target.taskStatus = 'deleted'
    target.completedAt = undefined
    target.taskErrorCode = undefined
    return
  }
  target.taskStatus = typeof handoff.task_status === 'string' ? handoff.task_status : target.taskStatus
  if (isCompletedTask(target)) target.completedAt ??= target.checkedAt
  else target.completedAt = undefined
  if ('task_error_code' in handoff) {
    target.taskErrorCode = typeof handoff.task_error_code === 'string' ? handoff.task_error_code : undefined
  }
}

function needsTaskRefresh(item: TrackedHandoff): boolean {
  return item.status === 'accepted'
    && !['canceled', 'cancelled', 'deleted'].includes(String(item.taskStatus || '').toLowerCase())
}

// 已接受只表示交接结束，长时间下载仍需在下次打开弹窗时回查。
function handoffRetentionPriority(item: TrackedHandoff): number {
  if (!handoffTerminalStatus(item.status)) return 2
  return item.taskStatus && !isCompletedTask(item) && trackedHandoffPriority(item) === 2 ? 1 : 0
}

function pruneTrackedHandoffs(now = Date.now()): void {
  for (const [id, item] of trackedHandoffs) {
    const retainedSince = item.completedAt ?? item.checkedAt
    if (!handoffRetentionPriority(item) && retainedSince > 0
      && now - retainedSince > TRACKED_HANDOFF_RETENTION_MS) {
      trackedHandoffs.delete(id)
    }
  }
  if (trackedHandoffs.size <= MAX_TRACKED_HANDOFFS) return
  const candidates = [...trackedHandoffs.entries()].sort((left, right) => {
    return handoffRetentionPriority(left[1]) - handoffRetentionPriority(right[1])
      || (left[1].checkedAt || 0) - (right[1].checkedAt || 0)
  })
  for (const [id] of candidates.slice(0, trackedHandoffs.size - MAX_TRACKED_HANDOFFS)) {
    trackedHandoffs.delete(id)
  }
}

async function persistHandoffTracker(): Promise<void> {
  pruneTrackedHandoffs()
  // 保留原有的最近 24 条记录，并让更早的待确认和下载中任务一并跨后台休眠恢复。
  const values = [...trackedHandoffs.values()].filter((item, index) =>
    index >= trackedHandoffs.size - 24 || handoffRetentionPriority(item) > 0)
  await browser.storage.session.set({ [HANDOFF_TRACKER_STORAGE_KEY]: values }).catch(() => undefined)
}

function scheduleHandoffPoll(delay = 120): void {
  if (handoffTrackerTimer) return
  handoffTrackerTimer = setTimeout(() => {
    handoffTrackerTimer = null
    void pollTrackedHandoffs()
  }, delay)
}

function sameTrackedHandoffTarget(
  tracked: TrackedHandoff,
  target: { tabId?: number; resourceId?: string; selectionKey?: string; url?: string; kind?: MediaResource['kind'] },
): boolean {
  if (tracked.tabId !== target.tabId) return false
  if (target.selectionKey && tracked.selectionKey) {
    return tracked.selectionKey === target.selectionKey
  }
  if (target.resourceId && tracked.resourceId === target.resourceId) return true
  if (target.url && tracked.url) {
    if (tracked.url === target.url) return true
    const kind = target.kind || classifyResource(target.url) || classifyResource(tracked.url) || 'file'
    return resourceFingerprint({ url: tracked.url, kind }) === resourceFingerprint({ url: target.url, kind })
  }
  return false
}

// 后台还要处理不会出现在弹窗列表中的已删除任务和交接失败记录。
function trackedHandoffPriority(tracked: TrackedHandoff): number {
  if (tracked.presentation === 'failed' || tracked.presentation === 'fallback') return 0
  const taskStatus = String(tracked.taskStatus || '').toLowerCase()
  if (tracked.status === 'accepted' && taskStatus === 'deleted') return 0
  const state = sendStateFromHandoff(tracked)
  if (state === 'queued' && taskStatus === 'unsupported') return 1
  return sendStatePriority(state)
}

function evictSupersededTrackedHandoffs(
  target: { tabId?: number; resourceId?: string; selectionKey?: string; url?: string; kind?: MediaResource['kind'] },
  forceResend = false,
  keepId = '',
): boolean {
  let evicted = false
  for (const [existingId, existing] of trackedHandoffs) {
    if (existingId === keepId) continue
    if (!sameTrackedHandoffTarget(existing, target)) continue
    if (forceResend ? existing.status !== 'pending' : trackedHandoffPriority(existing) < 2) {
      trackedHandoffs.delete(existingId)
      evicted = true
    }
  }
  return evicted
}

async function trackHandoff(handoffId: string, resource?: MediaResource, selectionKey?: string): Promise<TrackedHandoff> {
  await hydrateHandoffTracker()
  const { id: resourceId = '', tabId, url, kind } = resource ?? {}
  const id = String(handoffId || '')
  const current = trackedHandoffs.get(id)
  if (current) {
    if (resourceId && !current.resourceId) current.resourceId = resourceId
    if (kind) current.kind = kind
    if (selectionKey) current.selectionKey = selectionKey
    if (url) current.url = url
    if (validDownloadIdentity(tabId)) current.tabId = tabId
    if (current.resourceId || current.selectionKey || current.url) {
      evictSupersededTrackedHandoffs({
        tabId: current.tabId,
        resourceId: current.resourceId,
        selectionKey: current.selectionKey,
        url: current.url,
      }, false, id)
    }
    scheduleHandoffPoll()
    return current
  }
  if (resourceId || selectionKey || url) {
    evictSupersededTrackedHandoffs({ tabId, resourceId, selectionKey, url }, true, id)
  }
  const tracked: TrackedHandoff = {
    id,
    resourceId,
    kind,
    selectionKey,
    ...(url ? { url } : {}),
    tabId,
    status: 'pending',
    checkedAt: 0,
    failures: 0,
  }
  trackedHandoffs.set(id, tracked)
  scheduleHandoffPoll()
  await persistHandoffTracker()
  return tracked
}

async function recordHandoffStatus(item: TrackedHandoff, handoff: BrowserHandoffPayload, receiptId?: string) {
  const wasTerminal = handoffTerminalStatus(item.status)
  updateTrackedHandoff(item, handoff)
  if (!handoffTerminalStatus(item.status)) return
  // 重新核对旧回执不能覆盖用户后来恢复的站点设置。
  if (!wasTerminal) await rememberHandoffSuppression(handoff.suppression, item.kind)
  const requestId = receiptId || handoff.client_request_id
  if (requestId) {
    await directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY,
      current => current.filter(record => record.clientRequestId !== requestId)).catch(() => undefined)
  }
}

async function pollTrackedHandoffs(): Promise<void> {
  await hydrateHandoffTracker()
  if (handoffTrackerPolling) return
  const next = [...trackedHandoffs.values()]
    .filter(item => !handoffTerminalStatus(item.status)
      && (!item.failures || Date.now() - item.checkedAt >= PAUSED_FOLLOW_UP_RECHECK_MS))
    .sort((left, right) => left.checkedAt - right.checkedAt)[0]
  if (!next) return
  handoffTrackerPolling = true
  try {
    const response = await native({ op: 'handoff_status', handoff_id: next.id }, 2_500)
    if (!response?.ok || !response.handoff?.id) throw new Error(response?.error || '无法读取下载确认状态')
    await recordHandoffStatus(next, response.handoff)
  } catch {
    next.checkedAt = Date.now()
    next.failures += 1
    next.status = 'connection_lost'
  } finally {
    handoffTrackerPolling = false
    await persistHandoffTracker()
    const pending = [...trackedHandoffs.values()].filter(item => !handoffTerminalStatus(item.status))
    if (pending.length) {
      const now = Date.now()
      scheduleHandoffPoll(Math.min(...pending.map(item => item.failures
        ? Math.max(0, item.checkedAt + PAUSED_FOLLOW_UP_RECHECK_MS - now) : 900)))
    }
  }
}

async function waitForHandoffResolution(handoffId: string): Promise<boolean> {
  const deadline = Date.now() + 125_000
  const current = await trackHandoff(handoffId)
  // 重发会替换旧记录，等待旧回执时不能把它重新插入队列。
  while (trackedHandoffs.get(handoffId) === current && Date.now() < deadline) {
    if (handoffTerminalStatus(current.status)) return true
    await new Promise(resolve => setTimeout(resolve, 450))
  }
  return false
}

function schedulePausedFollowUpAccelerator(delay: number): void {
  if (pausedFollowUpAccelerator) return
  pausedFollowUpAccelerator = setTimeout(() => {
    pausedFollowUpAccelerator = null
    void continuePausedHandoffFollowups()
  }, Math.max(0, delay))
}

async function rememberPausedHandoffFollowUp(
  item: Browser.downloads.DownloadItem,
  handoffId: string,
): Promise<PausedHandoffFollowUp> {
  // 只在桌面确认接收后创建；先保存清理责任与稳定身份，避免 worker 休眠留下暂停副本或重启后误删复用 ID 的无关文件。
  const identity = await buildFollowUpDownloadIdentity(item)
  const record = await pausedFollowUpStore.remember({
    downloadId: item.id,
    handoffId,
    phase: 'cleanup',
    deadline: Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS,
    ...identity,
  })
  schedulePausedFollowUpAccelerator(PAUSED_FOLLOW_UP_RECHECK_MS)
  return record
}

type ResolvedFollowUpDownload =
  | { kind: 'matched', item: Browser.downloads.DownloadItem, rebound: boolean }
  | { kind: 'unmatched' }
  | { kind: 'error' }

async function resolveFollowUpBrowserDownload(
  record: PausedHandoffFollowUp,
  activeSessionId: string,
): Promise<ResolvedFollowUpDownload> {
  const sameSession = Boolean(record.sessionId && record.sessionId === activeSessionId)
  if (!sameSession && !hasStableFollowUpIdentity(record)) {
    return { kind: 'unmatched' }
  }
  let rawItems: Browser.downloads.DownloadItem[]
  try {
    rawItems = await browser.downloads.search(sameSession ? { id: record.downloadId } : {})
  } catch {
    return { kind: 'error' }
  }
  const candidates = await Promise.all(rawItems.map(async candidate => {
    const startTime = typeof candidate.startTime === 'string' && candidate.startTime.trim()
      ? candidate.startTime.trim()
      : undefined
    const needsUrlDigest = Boolean(record.sourceUrlDigest)
      && (!record.sourceStartedAt || startTime === record.sourceStartedAt)
    return {
      id: candidate.id,
      startTime,
      urlDigest: needsUrlDigest ? await downloadUrlDigest(candidate.url) : undefined,
      filename: typeof candidate.filename === 'string' && candidate.filename.trim()
        ? candidate.filename.trim()
        : undefined,
      totalBytes: candidate.totalBytes,
      fileSize: candidate.fileSize,
      item: candidate,
    }
  }))
  const selection = selectFollowUpDownloadCandidate(record, candidates, sameSession)
  if (selection.kind === 'unmatched') return { kind: 'unmatched' }
  return { kind: 'matched', item: selection.candidate.item, rebound: selection.rebound }
}

function bindFollowUpToMatchedItem(
  record: PausedHandoffFollowUp,
  item: Browser.downloads.DownloadItem,
  activeSessionId: string,
): PausedHandoffFollowUp {
  const completedFields = completedDownloadStableFields(item)
  return {
    ...record,
    downloadId: item.id,
    sessionId: activeSessionId,
    ...(record.sourceFilename ? {} : completedFields.sourceFilename ? { sourceFilename: completedFields.sourceFilename } : {}),
    ...(record.sourceTotalBytes !== undefined ? {} : completedFields.sourceTotalBytes !== undefined ? { sourceTotalBytes: completedFields.sourceTotalBytes } : {}),
  }
}

async function resumeFollowUpDownload(
  record: PausedHandoffFollowUp,
  activeSessionId: string,
): Promise<boolean> {
  const resolved = await resolveFollowUpBrowserDownload(record, activeSessionId)
  if (resolved.kind === 'error') return false
  if (resolved.kind === 'unmatched') return true
  const bound = bindFollowUpToMatchedItem(record, resolved.item, activeSessionId)
  return resumeBrowserDownload(resolved.item, true, bound)
}

async function retryPausedFollowUp(record: PausedHandoffFollowUp): Promise<void> {
  await pausedFollowUpStore.remember({
    ...record,
    deadline: Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS,
  })
  schedulePausedFollowUpAccelerator(PAUSED_FOLLOW_UP_RECHECK_MS)
}

/**
 * Continue the lifecycle of paused browser downloads left behind by a takeover.
 * storage.local plus this pass are the reliable carriers across service-worker
 * suspension and browser restart; bare setTimeout only accelerates the alive-worker case. A record
 * stays until the desktop proves success (remove the browser copy) or failure
 * (resume it) — uncertainty keeps the item visibly paused for the user.
 */
export function isParkedBrowserDownload(
  item: Pick<Browser.downloads.DownloadItem, 'paused' | 'state' | 'canResume' | 'error'>,
): boolean {
  return item.paused === true
    || item.state === 'complete'
    || (item.state === 'interrupted' && item.canResume === true && item.error !== 'USER_CANCELED')
}

async function continuePausedHandoffFollowups(): Promise<void> {
  if (pausedFollowUpPass) return
  pausedFollowUpPass = true
  try {
    await pausedFollowUpStore.hydrate()
    const activeSessionId = await currentBrowserSessionId()
    for (const record of pausedFollowUpStore.list()) {
      if (record.deadline > Date.now()) continue
      const followUpKey = record.clientRequestId || record.handoffId
      if (pausedFollowUpsInFlight.has(followUpKey)) continue
      pausedFollowUpsInFlight.add(followUpKey)
      try {
        // Firefox reassigns numeric download IDs from 0 after restart. Verify
        // unique download identity before any cleanup, resume, or removal across
        // all follow-up phases (`cleanup`, `resolution`, `readiness`).
        const resolved = await resolveFollowUpBrowserDownload(record, activeSessionId)
        if (resolved.kind === 'error') {
          await retryPausedFollowUp(record)
          continue
        }
        if (resolved.kind === 'unmatched') {
          await pausedFollowUpStore.drop(followUpKey)
          continue
        }
        const browserItem = resolved.item
        const effectiveRecord = bindFollowUpToMatchedItem(record, browserItem, activeSessionId)
        if (effectiveRecord.phase === 'cleanup') {
          const removed = await removeBrowserDownload(browserItem, false, effectiveRecord)
          if (removed) {
            await pausedFollowUpStore.drop(followUpKey)
          } else {
            const attempts = (effectiveRecord.cleanupAttempts || 0) + 1
            if (attempts >= 6) {
              await pausedFollowUpStore.drop(followUpKey)
            } else {
              await retryPausedFollowUp({ ...effectiveRecord, cleanupAttempts: attempts })
            }
          }
          continue
        }
        // The user may resume, cancel, finish or erase the browser item while
        // Core is unreachable. That is an explicit browser-side ownership
        // decision; never resume it again or remove its file on a later alarm.
        if (!isParkedBrowserDownload(browserItem)) {
          await pausedFollowUpStore.drop(followUpKey)
          continue
        }
        let handoff: BrowserHandoffPayload = {}
        try {
          const response = await native({ op: 'handoff_status', ...(effectiveRecord.clientRequestId
            ? { client_request_id: effectiveRecord.clientRequestId } : { handoff_id: effectiveRecord.handoffId }) }, 2_500)
          if (response?.ok) handoff = (response.handoff || {}) as BrowserHandoffPayload
        } catch {
          // An unreachable desktop must not resume or remove anything.
        }
        const step = stepPausedHandoffFollowUp(effectiveRecord, handoff, Date.now(), PAUSED_FOLLOW_UP_RECHECK_MS)
        if (step.kind === 'keep-paused') {
          await pausedFollowUpStore.remember(step.followUp)
          continue
        }
        if (step.kind === 'resume-download') {
          const resumed = await resumeFollowUpDownload(effectiveRecord, activeSessionId)
          if (resumed) await pausedFollowUpStore.drop(followUpKey)
          else await retryPausedFollowUp(effectiveRecord)
          continue
        }
        const removed = await removeBrowserDownload(browserItem, true, effectiveRecord)
        if (removed) await pausedFollowUpStore.drop(followUpKey)
        else await retryPausedFollowUp(effectiveRecord)
      } finally {
        pausedFollowUpsInFlight.delete(followUpKey)
      }
    }
  } finally {
    pausedFollowUpPass = false
  }
  // Every phase uses its earliest persisted deadline while the worker stays
  // alive; the alarm covers suspension.
  const parked = pausedFollowUpStore.list()[0]
  if (parked) schedulePausedFollowUpAccelerator(parked.deadline - Date.now())
}

function samePageOrSiteVideo(left: string, right: string): boolean {
  return pageIdentity(left) === pageIdentity(right) || sameSiteVideoIdentity(left, right)
}

async function saveResource(resource: Omit<MediaResource, 'id' | 'seenAt'>, tabId = -1, expectedPageUrl?: string) {
  const kind = resource.kind || classifyResource(resource.url, resource.mimeType)
  if (!kind) return
  let pageUrl = resource.pageUrl || ''
  if (tabId >= 0) {
    // A media player may live in a CDN iframe. The user-facing source page is
    // still the browser tab URL, not the iframe/media host. This gives the
    // handoff a stable Referer fallback and prevents an iframe URL from
    // becoming the incorrectly advertised source page.
    pageUrl = await topLevelPageUrl(tabId, pageUrl)
  }
  // Async inspection must not adopt a newly navigated tab's page identity,
  // unless it was a same-video SPA URL rewrite (e.g. history.replaceState).
  if (expectedPageUrl !== undefined && !samePageOrSiteVideo(pageUrl, expectedPageUrl)) return false
  const key = pageResourceKey(tabId, pageUrl)
  const merged = await resourceSessionStore.update(key, resources => mergeResources(
    resources,
    { ...resource, pageUrl, kind, id: resourceId(resource.url), seenAt: Date.now() },
    100,
    true,
  ))
  await setResourceBadge(tabId, merged)
  return true
}

function badgeText(resources: MediaResource[]): string {
  const count = compactResources(resources.filter(resource => resource.evidence?.includes('playback_confirmed')), 100).length
  return count ? String(Math.min(99, count)) : ''
}

async function setResourceBadge(tabId: number, resources: MediaResource[]): Promise<void> {
  if (tabId < 0) return
  await browser.action.setBadgeText({ tabId, text: badgeText(resources) }).catch(() => undefined)
}

/**
 * The popup must never be responsible for clearing the red counter.  An MV3
 * worker can be resumed long after an inactive tab's page has changed, so
 * reload the page-scoped cache on activation and drop expired observations.
 */
async function refreshTabBadge(tabId: number): Promise<void> {
  if (tabId < 0) return
  const pageUrl = await topLevelPageUrl(tabId)
  if (!/^https?:\/\//i.test(pageUrl)) {
    await setResourceBadge(tabId, [])
    return
  }
  const key = pageResourceKey(tabId, pageUrl)
  const resources = await resourceSessionStore.update(
    key,
    current => compactResources(pruneExpiredResources(current), 100, true),
  )
  await setResourceBadge(tabId, resources)
}

async function refreshOpenTabBadges(): Promise<void> {
  const tabs = await browser.tabs.query({}).catch(() => [])
  await Promise.all(tabs
    .map(tab => Number(tab.id))
    .filter(tabId => Number.isInteger(tabId) && tabId >= 0)
    .map(tabId => refreshTabBadge(tabId)))
}

function refreshOpenTabBadgesWhenDue(): void {
  // Badge expiry stays on the slow cadence the dedicated alarm used to run
  // with; the shared worker alarm only checks the clock here.
  const now = Date.now()
  if (now - lastBadgeRefreshAt < BADGE_REFRESH_MINIMUM_MS) return
  lastBadgeRefreshAt = now
  void refreshOpenTabBadges().catch(error => console.warn('HLS Downloader badge refresh failed', error))
}

async function sendCapturedResource(tabId: number, resource: Omit<MediaResource, 'id' | 'seenAt'>, sourceFramePageUrl?: string): Promise<void> {
  if (tabId < 0) return
  const publicResource = stripHeadersForRenderer(resource)
  const message = { type: 'captured-resource', resource: publicResource, ...(sourceFramePageUrl ? { sourceFramePageUrl } : {}) }
  const frameId = Number(resource.frameId)
  if (Number.isInteger(frameId) && frameId >= 0) {
    await browser.tabs.sendMessage(tabId, message, { frameId }).catch(() => undefined)
    return
  }
  await browser.tabs.sendMessage(tabId, message).catch(() => undefined)
}

function nativeErrorCode(error: unknown): string {
  // 端口仍在但请求超时：宿主或 Core 卡住，归为下载引擎无响应。
  return error instanceof NativeHostError ? error.code : 'core_unreachable'
}

async function native(message: Record<string, unknown>, timeoutMs?: number): Promise<any> {
  if (!nativeBridge) {
    throw new NativeBridgeError('插件连接尚未初始化', 'bridge_closed', true)
  }
  const identity = extensionIdentity()
  const operation = String(message.op || '')
  // Passive background pings must not retry-spam when Core is stopped/offline.
  const retryCount = (operation === 'ping' && message.interactive === true)
    || new Set([
      'offer', 'recover_offer', 'offer_local_file', 'handoff_status', 'media_push', 'media_push_status',
    ]).has(operation)
    ? 1 : 0
  const payload = {
    ...message,
    version: identity.version,
    client_id: await browserClientId(),
    browser: identity.browser,
  }
  return nativeBridge.request(payload, timeoutMs, retryCount)
}

async function pingDesktop(): Promise<any> {
  const raw = await native({ op: 'ping' })
  if (raw?.ok !== true) return raw
  const response = takeoverSettingsSync
    ? await takeoverSettingsSync.applyPing(raw)
    : raw
  if (response?.ok) lastDesktopPingAt = Date.now()
  return response
}

// Abort both pending probes and response body reads when their page disappears.
const adaptiveInspectionPages = new Map<number, AbortController>()
const activeAdaptiveInspections = new Map<string, AbortController>()

async function inspectAdaptive(resource: Omit<MediaResource, 'id' | 'seenAt'>, tabId = -1): Promise<void> {
  // Only inspect page-owned GET responses. Extension probes must not recursively
  // trigger more probes, and a POST manifest must never be reissued as a GET.
  if (tabId < 0 || (resource.method && resource.method.toUpperCase() !== 'GET')
    || (resource.statusCode !== undefined
      && (resource.statusCode < 200 || resource.statusCode >= 300 || [204, 205].includes(resource.statusCode)))) return
  const pageController = adaptiveInspectionPages.get(tabId) || new AbortController()
  adaptiveInspectionPages.set(tabId, pageController)
  let inspectionController: AbortController | undefined
  const isCurrentPage = () => !pageController.signal.aborted && !inspectionController?.signal.aborted
    && adaptiveInspectionPages.get(tabId) === pageController
  const normalized = {
    ...resource,
    url: canonicalMediaUrl(resource.url, resource.kind),
  }
  if (!['hls', 'dash'].includes(normalized.kind)) return
  const inspectionKey = await adaptiveInspectionKey(normalized, tabId)
  if (!isCurrentPage()) return
  if (resource.inspected) {
    // A master without a known child still needs the bounded rendition probe.
    if (resource.kind !== 'hls' || resource.manifestType === 'media' || resource.isLive !== undefined) {
      activeAdaptiveInspections.get(inspectionKey)?.abort()
      inspectedAdaptive.claim(inspectionKey)
      return
    }
  }
  if (!inspectedAdaptive.claim(inspectionKey)) return
  if (activeAdaptiveInspections.size >= 8) {
    inspectedAdaptive.defer(inspectionKey, 1_000)
    return
  }
  inspectionController = new AbortController()
  activeAdaptiveInspections.set(inspectionKey, inspectionController)
  try {
    const sourcePageUrl = await topLevelPageUrl(tabId, resource.pageUrl || '')
    if (!isCurrentPage()) return
    if (!isSafeInspectionTarget(normalized.url, sourcePageUrl)) return
    const probeResource = {
      ...normalized,
      signal: AbortSignal.any([pageController.signal, inspectionController.signal]),
      requestContextForUrl: async (url: string) => {
        if (!isCurrentPage()) throw new Error('媒体来源页面已变化')
        const parsedTarget = new URL(url)
        if (parsedTarget.protocol !== 'http:' && parsedTarget.protocol !== 'https:') {
          throw new Error('仅允许检查 HTTP(S) 清单')
        }
        const chain = requestChains.find({ url, referrer: resource.pageUrl, frameId: resource.frameId,
          ...(url === normalized.url ? { requestId: resource.replayContext?.request_id, responseIdentity: resource.responseIdentity } : {}),
        }, Date.now(), tabId, true, 'exact')
        if (chain && chain.method.toUpperCase() !== 'GET') throw new Error('不能重放非 GET 清单请求')
        const sameOrigin = parsedTarget.origin === new URL(normalized.url).origin
        // Refuse background probes from public pages into loopback/LAN endpoints
        // unconditionally (even for opaque/observed chains) while preserving
        // normal public multi-CDN HLS/DASH renditions and local dev pages.
        if (!isSafeInspectionTarget(url, sourcePageUrl)) {
          throw new Error('拒绝向内网或本机地址发起清单检查')
        }
        const requestHeaders = chain?.requestHeaders || (sameOrigin ? normalized.requestHeaders : undefined)
        // Captured empty Referer/Origin is authoritative. Only unobserved
        // requests use the source frame as a fallback, never another CDN's token.
        const identity = requestHeaders !== undefined
          ? capturedRequestIdentity(requestHeaders)
          : resourceRequestIdentity({ pageUrl: resource.pageUrl })
        const inspectionHeaders: Record<string, string> = {}
        if (identity.referer) inspectionHeaders.referer = identity.referer
        if (identity.origin) inspectionHeaders.origin = identity.origin
        if (chain || sameOrigin || url === normalized.url) {
          const cookie = await cookiesFor((await settings()).authorizedCookieHosts, url, sourcePageUrl, tabId, resource.frameId ?? 0)
          if (cookie) inspectionHeaders.cookie = cookie
        }
        if (!isCurrentPage()) throw new Error('媒体来源页面已变化')
        return { requestHeaders, inspectionHeaders }
      },
    }
    const metadata = normalized.kind === 'hls'
      ? await inspectHlsResource(probeResource)
      : await inspectDashResource(probeResource)
    // An old response must not be relabelled with the tab's new source page,
    // except for same-video SPA query canonicalization (history.replaceState).
    if (!isCurrentPage() || !samePageOrSiteVideo(await topLevelPageUrl(tabId, sourcePageUrl), sourcePageUrl) || !isCurrentPage()) return
    if (metadata) {
      const enriched = {
        ...normalized,
        ...metadata,
        evidence: [...new Set([...(normalized.evidence || []), 'manifest_inspection'])].slice(-16),
        owner: normalized.owner || 'manifest',
        confidence: Math.max(boundedConfidence(normalized.confidence), 0.96),
        replayContext: { ...(normalized.replayContext || {}), method: 'GET' },
      }
      if (!isCurrentPage() || !await saveResource(enriched, tabId, sourcePageUrl)) return
      const currentTopPage = await topLevelPageUrl(tabId, sourcePageUrl)
      if (!isCurrentPage() || !samePageOrSiteVideo(currentTopPage, sourcePageUrl) || !isCurrentPage()) return
      const sourceFramePageUrl = normalized.evidence?.includes('site_player_metadata') && youtubePageVideoId(normalized.pageUrl || '')
        ? normalized.pageUrl : undefined
      await sendCapturedResource(tabId, { ...enriched, pageUrl: currentTopPage || enriched.pageUrl }, sourceFramePageUrl)
    } else {
      // A response can be temporarily unauthorized, truncated or not yet a
      // real manifest. Back off to avoid doubling every live poll, but do not
      // keep the URL blind for the full success TTL.
      inspectedAdaptive.defer(inspectionKey)
    }
  } catch {
    // A transient CDN/auth failure must not permanently suppress inspection.
    // The captured manifest remains downloadable and the next observation can retry.
    if (isCurrentPage()) inspectedAdaptive.defer(inspectionKey)
  } finally {
    if (activeAdaptiveInspections.get(inspectionKey) === inspectionController) {
      activeAdaptiveInspections.delete(inspectionKey)
    }
  }
}

function successfulChainForResource(resource: MediaResource, explicitChain?: RequestChain): RequestChain | undefined {
  const isMatchingSuccess = (candidate: RequestChain | undefined): candidate is RequestChain => {
    if (!candidate || candidate.statusCode < 200 || candidate.statusCode >= 400) return false
    const finalUrl = canonicalMediaUrl(candidate.finalUrl, resource.kind)
    return matchesResourceRequest(resource, finalUrl)
  }
  if (isMatchingSuccess(explicitChain)) return explicitChain
  const found = resource.tabId !== undefined && resource.tabId >= 0
    ? requestChains.find({ url: resource.url, referrer: resource.pageUrl || '', frameId: resource.frameId,
      requestId: resource.replayContext?.request_id, responseIdentity: resource.responseIdentity }, Date.now(), resource.tabId, true)
    : requestChains.find({ url: resource.url, referrer: resource.pageUrl || '', frameId: resource.frameId,
      requestId: resource.replayContext?.request_id, responseIdentity: resource.responseIdentity }, Date.now(), undefined, true)
  return isMatchingSuccess(found) ? found : undefined
}

function matchesResourceRequest({ kind, url }: MediaResource, requestUrl: string): boolean {
  // Quality belongs to the user's selection. The browser requested the manifest URL itself.
  return resourceFingerprint({ kind, url }) === resourceFingerprint({ kind, url: requestUrl })
}

function firstValidDownloadIdentity(...candidates: Array<number | undefined>): number | undefined {
  return candidates.find((value): value is number => validDownloadIdentity(value))
}

function findBrowserDownloadChain(
  download: DownloadLike,
  now: number,
  preferredTabId: number | undefined,
  successfulOnly: boolean,
): RequestChain | undefined {
  const direct = requestChains.find(download, now, preferredTabId, successfulOnly, 'exact')
  if (direct) return direct
  if (validDownloadIdentity(preferredTabId) || validDownloadIdentity(download.tabId)) {
    const unattributed = requestChains.find(
      { ...download, tabId: undefined, frameId: undefined },
      now,
      undefined,
      successfulOnly,
      'exact',
    )
    if (unattributed && !validDownloadIdentity(unattributed.tabId)) return unattributed
  }
  return undefined
}

function markPreOfferError(error: unknown): Error {
  const normalized = error instanceof Error ? error : new Error(errorText(error))
  return Object.assign(normalized, { preOffer: true })
}

function isPreOfferError(error: unknown): boolean {
  return Boolean(error && typeof error === 'object' && (error as { preOffer?: unknown }).preOffer === true)
}

async function readyResourceChain(
  resource: MediaResource,
  explicitChain?: RequestChain,
  options: Pick<ResourceRequestOptions, 'allowUnverified'> = {},
): Promise<RequestChain | undefined> {
  let chain = successfulChainForResource(resource, explicitChain)
  if (!usesShortLivedMediaSignature(resource)) return chain
  const isChainSignatureUsable = (candidate: RequestChain | undefined): candidate is RequestChain =>
    Boolean(candidate && isShortLivedMediaSignatureUsable({ ...resource, url: candidate.finalUrl }))
  if ((options.allowUnverified || resource.kind === 'file') && isShortLivedMediaSignatureUsable(resource)) {
    if (isChainSignatureUsable(chain)) return chain
    if (isChainSignatureUsable(explicitChain)) return explicitChain
    return undefined
  }
  // A Performance/media-element observation may arrive before the browser has
  // received its signed response. Do not hand the desktop a raw s/e/_t URL in
  // that gap: wait briefly for the real request and use its latest signature.
  for (let attempt = 0; attempt < 12; attempt += 1) {
    if (chain && isShortLivedMediaSignatureUsable({ ...resource, url: chain.finalUrl })) return chain
    if (attempt < 11) await new Promise(resolve => setTimeout(resolve, 125))
    chain = successfulChainForResource({ ...resource, responseIdentity: undefined,
      replayContext: { ...resource.replayContext, request_id: '' } })
  }
  throw new Error('浏览器尚未获得可用的短效签名媒体链接；请让视频继续播放或刷新页面后重试')
}

interface ResourceRequestOptions {
  allowUnverified?: boolean
  browserDownload?: DownloadLike
  browserRequestId?: string
  desktopReady?: boolean
  explicitUserAction?: boolean
  forceResend?: boolean
  resourceCookies?: ReplayCookie[]
  tabId?: number
  frameId?: number
}

async function resourceRequest(
  resource: MediaResource,
  explicitChain?: RequestChain,
  options: ResourceRequestOptions = {},
) {
  const resolvedTabId = firstValidDownloadIdentity(resource.tabId, options.tabId, explicitChain?.tabId)
  const resolvedFrameId = firstValidDownloadIdentity(resource.frameId, options.frameId, explicitChain?.frameId)
  resource = {
    ...resource,
    url: canonicalMediaUrl(resource.url, resource.kind),
    ...(resolvedTabId !== undefined ? { tabId: resolvedTabId } : {}),
    ...(resolvedFrameId !== undefined ? { frameId: resolvedFrameId } : {}),
  }
  const pageUrl = await topLevelPageUrl(resource.tabId ?? -1, resource.pageUrl || '')
  const findChain = () => {
    if (options.browserDownload) {
      return findBrowserDownloadChain(options.browserDownload, Date.now(), resource.tabId, true)
    }
    const found = resource.tabId !== undefined && resource.tabId >= 0
      ? requestChains.find({ url: resource.url, referrer: pageUrl, frameId: resource.frameId,
        requestId: resource.replayContext?.request_id, responseIdentity: resource.responseIdentity }, Date.now(), resource.tabId, true)
      : requestChains.find({ url: resource.url, referrer: pageUrl, frameId: resource.frameId,
        requestId: resource.replayContext?.request_id, responseIdentity: resource.responseIdentity }, Date.now(), undefined, true)
    return !resource.method || found?.method.toUpperCase() === resource.method.toUpperCase() ? found : undefined
  }
  let chain = !options.browserDownload && usesShortLivedMediaSignature(resource)
    ? await readyResourceChain({ ...resource, pageUrl }, explicitChain, { allowUnverified: options.allowUnverified })
    : explicitChain || findChain()
  // 点击前接管尚未发出 GET；同 URL 的旧 POST 不能成为这次链接点击的请求体。
  if (resource.method && chain?.method.toUpperCase() !== resource.method.toUpperCase()) chain = undefined
  const alreadyObserved = Boolean(
    (resource.statusCode !== undefined && resource.statusCode >= 200 && resource.statusCode < 400)
    || resource.evidence?.includes('response_headers')
    || resource.inspected === true
  )
  const hasResponseIdentity = Object.keys(resource.responseIdentity || {}).length > 0
  const isAmbiguousIdentity = () => hasResponseIdentity && (
    resource.replayContext?.request_id === ''
    || requestChains.resolve({
      url: resource.url, referrer: pageUrl, frameId: resource.frameId,
      requestId: resource.replayContext?.request_id, responseIdentity: resource.responseIdentity,
    }, Date.now(), resource.tabId !== undefined && resource.tabId >= 0 ? resource.tabId : undefined, true).kind === 'ambiguous'
  )
  const mustVerifyIdentity = hasResponseIdentity && (!alreadyObserved || isAmbiguousIdentity())
  const skipChainPollForFreshSignedFile = !mustVerifyIdentity
    && resource.kind === 'file'
    && usesShortLivedMediaSignature(resource)
    && isShortLivedMediaSignatureUsable(resource)
  if (!chain && (!options.allowUnverified || mustVerifyIdentity) && !skipChainPollForFreshSignedFile) {
    // A visible URL is not by itself a browser request. Replaying a page
    // controller or stale signed gateway without a successful response chain
    // is how HTML pages became download tasks. Close the short observation
    // race, then fail closed for ordinary media/files.
    for (let attempt = 0; !chain && attempt < 8; attempt += 1) {
      await new Promise(resolve => setTimeout(resolve, 75))
      chain = findChain()
    }
    if (!chain && hasResponseIdentity && (!alreadyObserved || isAmbiguousIdentity())) {
      throw new Error('无法唯一关联该媒体响应与浏览器请求；请继续播放后重试')
    }
    const successfulResponse = resource.statusCode !== undefined
      && resource.statusCode >= 200 && resource.statusCode < 400
    if (!chain && !successfulResponse && resource.kind !== 'hls' && resource.kind !== 'dash' && resource.inspected !== true) {
      throw new Error('浏览器尚未确认该媒体请求；请继续播放或重新点击下载')
    }
  }
  return { chain, pageUrl }
}

async function resourcePayload(
  resource: MediaResource,
  explicitChain?: RequestChain,
  options: ResourceRequestOptions = {},
) {
  const initialTabId = firstValidDownloadIdentity(resource.tabId, options.tabId, explicitChain?.tabId)
  const initialFrameId = firstValidDownloadIdentity(resource.frameId, options.frameId, explicitChain?.frameId)
  resource = {
    ...resource,
    url: canonicalMediaUrl(resource.url, resource.kind),
    ...(initialTabId !== undefined ? { tabId: initialTabId } : {}),
    ...(initialFrameId !== undefined ? { frameId: initialFrameId } : {}),
  }
  const { chain, pageUrl } = await resourceRequest(resource, explicitChain, options)
  const effectiveTabId = firstValidDownloadIdentity(resource.tabId, options.tabId, chain?.tabId) ?? -1
  const effectiveFrameId = firstValidDownloadIdentity(resource.frameId, options.frameId, chain?.frameId) ?? 0
  const pageChain = effectiveTabId >= 0
    ? requestChains.pageContext(effectiveTabId, pageUrl)
    : undefined
  if (chain) {
    const freshUrl = canonicalMediaUrl(chain.finalUrl, resource.kind)
    if (matchesResourceRequest(resource, freshUrl)
      && (!usesShortLivedMediaSignature(resource)
        || isShortLivedMediaSignatureUsable({ ...resource, url: freshUrl }))) {
      // LL-HLS and signed files keep refreshing while the selection panel is
      // open. Always hand off the most recently successful browser request,
      // not a stale Performance/fetch observation rendered by the page.
      resource = { ...resource, url: freshUrl, seenAt: Math.max(resource.seenAt || 0, chain.updatedAt) }
    }
  }
  // The source-page request is the stable default.  Individual media/CDN
  // chains remain in request_contexts and take precedence for their origin.
  const pageIdentity = resourceRequestIdentity({
    pageUrl,
    requestHeaders: pageChain?.requestHeaders || resource.requestHeaders,
  }, navigator.userAgent)
  const identity = resourceRequestIdentity(resource, navigator.userAgent)
  const chainIdentity = resourceRequestIdentity({
    pageUrl,
    requestHeaders: chain?.requestHeaders || resource.requestHeaders,
  }, navigator.userAgent)
  // The browser address bar is the source page advertised to the desktop app.
  // A main-frame navigation's Referer is the page *before* the current page,
  // so never use it as the media request's default.
  const sourceIdentity = {
    referer: pageUrl || chainIdentity.referer || pageIdentity.referer || identity.referer,
    origin: chainIdentity.origin || pageIdentity.origin || identity.origin,
    userAgent: pageIdentity.userAgent || chainIdentity.userAgent || identity.userAgent,
  }
  const selectedAudioUrl = (() => {
    const raw = String(resource.audioUrl || '').trim()
    if (!raw) return ''
    try {
      const parsed = new URL(raw)
      return parsed.protocol === 'http:' || parsed.protocol === 'https:' ? parsed.href : ''
    } catch {
      return ''
    }
  })()
  const requestContexts: Record<string, Record<string, unknown>> = {}
  let resourceCookie: string | undefined
  if (effectiveTabId >= 0) {
    const cookieSnapshots = new Map<string, Promise<ReplayCookie[]>>()
    const addRequestContext = async (requestUrl: string, requestHeaders: Record<string, string> | undefined) => {
      let origin = ''
      try { origin = new URL(requestUrl).origin } catch {}
      if (!origin) return
      const scopedIdentity = capturedRequestIdentity(requestHeaders, navigator.userAgent)
      let snapshot = cookieSnapshots.get(origin)
      if (!snapshot) {
        snapshot = origin === new URL(resource.url).origin && options.resourceCookies !== undefined
          ? Promise.resolve(options.resourceCookies)
          : cookieRecordsFor((await settings()).authorizedCookieHosts, requestUrl, pageUrl, effectiveTabId, effectiveFrameId, true)
        cookieSnapshots.set(origin, snapshot)
      }
      const cookies = await snapshot
      if (origin === new URL(resource.url).origin) resourceCookie = cookieHeaderForUrl(cookies, resource.url)
      const context = {
        request_headers: replayableRequestHeaders(
          requestHeaders,
          cookiePermissionAllows(requestUrl, pageUrl, (await settings()).authorizedCookieHosts),
        ),
        referer: scopedIdentity.referer,
        origin: scopedIdentity.origin,
        user_agent: scopedIdentity.userAgent,
      }
      const pathname = new URL(requestUrl).pathname
      const path = pathname.slice(0, pathname.lastIndexOf('/') + 1)
      requestContexts[origin] = {
        ...context,
        cookie: cookieHeaderForUrl(cookies, requestUrl), cookies,
        path_contexts: { ...(requestContexts[origin]?.path_contexts as Record<string, unknown> || {}), [path]: context },
        url_contexts: { ...(requestContexts[origin]?.url_contexts as Record<string, unknown> || {}), [requestUrl.split('#', 1)[0]]: context },
      }
    }
    // 普通文件只重放自身请求；HLS/DASH 及双轨分离媒体保留与该媒体清单或已知分片/音轨/密钥同源的请求上下文，
    // 避免采集同标签页里无关第三方接口（如 SSO/社交小部件）的全路径 Cookie。
    const relatedMediaOrigins = new Set<string>()
    const rememberOrigin = (candidate?: string) => {
      if (!candidate) return
      try {
        const parsed = new URL(candidate)
        if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
          relatedMediaOrigins.add(parsed.origin)
        }
      } catch {}
    }
    rememberOrigin(resource.url)
    rememberOrigin(selectedAudioUrl)
    for (const variant of resource.variants || []) {
      rememberOrigin(variant.url)
      rememberOrigin(variant.audioUrl)
    }
    for (const track of resource.audioTracks || []) rememberOrigin(track.url)
    for (const candidate of resource.renditionUrls || []) rememberOrigin(candidate)
    for (const candidate of resource.playbackUrls || []) rememberOrigin(candidate)
    for (const candidate of resource.playbackPatterns || []) rememberOrigin(candidate)
    const contexts = resource.kind === 'hls' || resource.kind === 'dash' || Boolean(selectedAudioUrl)
      ? requestChains.contextsForPage(effectiveTabId, resource.pageUrl || pageUrl,
        Date.now(), 32, chain?.frameId ?? effectiveFrameId, chain?.pageUrl)
        .filter(context => {
          try {
            const origin = new URL(context.finalUrl).origin
            if (relatedMediaOrigins.has(origin)) return true
          } catch {
            return false
          }
          const mime = (context.responseHeaders?.['content-type'] || '').toLowerCase()
          const path = context.finalUrl.split(/[?#]/, 1)[0].toLowerCase()
          return context.type === 'media'
            || mime.startsWith('video/') || mime.startsWith('audio/')
            || mime.includes('mpegurl') || mime.includes('dash+xml') || mime.includes('mp2t')
            || /\.(?:m3u8?|mpd|ts|m4s|m4a|m4v|mp4|webm|cmfv|cmfa|key|vtt|srt|ttml)$/.test(path)
        })
      : []
    // 最后应用所选媒体；其他音轨/密钥保留精确身份，目录默认使用最新请求。
    for (const context of contexts.filter(context => context.requestId !== chain?.requestId).reverse()) {
      await addRequestContext(context.finalUrl, context.requestHeaders)
    }
    let resourceOrigin = ''
    try { resourceOrigin = new URL(resource.url).origin } catch {}
    let manifestOrigin = ''
    if (resource.manifestUrl) {
      try { manifestOrigin = new URL(resource.manifestUrl).origin } catch {}
    }
    const resourceHeadersMatchOrigin = !manifestOrigin || !resourceOrigin || manifestOrigin === resourceOrigin
    const sameOriginFallbackHeaders = resourceHeadersMatchOrigin ? resource.requestHeaders : undefined
    const basicFallbackHeaders = {
      referer: resource.pageUrl || pageUrl,
      'user-agent': navigator.userAgent,
    }
    if (selectedAudioUrl) {
      let audioOrigin = ''
      try { audioOrigin = new URL(selectedAudioUrl).origin } catch {}
      if (audioOrigin && !requestContexts[audioOrigin]) {
        const audioSameOrigin = Boolean(resourceOrigin && audioOrigin === resourceOrigin)
        await addRequestContext(
          selectedAudioUrl,
          audioSameOrigin ? (chain?.requestHeaders || sameOriginFallbackHeaders || basicFallbackHeaders) : basicFallbackHeaders,
        )
      }
    }
    if (chain) await addRequestContext(chain.finalUrl, chain.requestHeaders)
    if (!chain) {
      // Variant URLs parsed from a master HLS playlist are often chosen before
      // the browser fetches them. Reuse that master request's captured headers
      // only when the selected variant shares the master's origin.
      await addRequestContext(resource.url, sameOriginFallbackHeaders || basicFallbackHeaders)
    }
  }
  const explicitResourceCookie = options.resourceCookies !== undefined
    ? cookieHeaderForUrl(options.resourceCookies, resource.url)
    : undefined
  const replay = replayablePostRequest(chain)
  const extension = extensionIdentity()
  if (String(resource.method || '').toUpperCase() === 'POST' && !replay.request_body) {
    throw new Error('此 POST 下载包含无法安全重放的请求体；请让浏览器完成本次下载后再导入文件')
  }
  let topResourceOrigin = ''
  try { topResourceOrigin = new URL(resource.url).origin } catch {}
  let topManifestOrigin = ''
  if (resource.manifestUrl) {
    try { topManifestOrigin = new URL(resource.manifestUrl).origin } catch {}
  }
  const topFallbackHeaders = (!topManifestOrigin || !topResourceOrigin || topManifestOrigin === topResourceOrigin)
    ? resource.requestHeaders
    : undefined
  return {
    url: resource.url,
    ...(selectedAudioUrl ? { audio_url: selectedAudioUrl } : {}),
    filename: suggestedResourceFilename(resource),
    title: resource.title || '',
    mime_type: resource.mimeType || '',
    size: resource.size || 0,
    source_page_url: pageUrl,
    resource_kind: resource.kind === 'hls' && resource.isLive === true ? 'live' : resource.kind,
    preferred_bandwidth: resource.preferredBandwidth || 0,
    preferred_height: resource.preferredHeight || 0,
    preferred_variant_id: resource.preferredVariantId || '',
    referer: sourceIdentity.referer || identity.referer,
    origin: sourceIdentity.origin || identity.origin,
    cookie: resourceCookie ?? explicitResourceCookie ?? await cookiesFor((await settings()).authorizedCookieHosts, resource.url, pageUrl, effectiveTabId, effectiveFrameId),
    user_agent: sourceIdentity.userAgent || identity.userAgent,
    request_headers: replayableRequestHeaders(
      chain?.requestHeaders || topFallbackHeaders,
      cookiePermissionAllows(resource.url, pageUrl, (await settings()).authorizedCookieHosts),
    ),
    request_contexts: requestContexts,
    evidence: [...new Set((resource.evidence || []).map(value => String(value).trim()).filter(Boolean))].slice(0, 16),
    owner: String(resource.owner || '').slice(0, 160),
    confidence: boundedConfidence(resource.confidence),
    replay_context: replayMetadata(resource.replayContext),
    ...replay,
    extension_version: extension.version,
    extension_client_id: await browserClientId(),
    extension_browser: extension.browser,
  }
}

// 核对不能走普通下载分支：原请求可能已经被接受，普通点击此时会创建新的交接。
async function recheckDownload(resource: MediaResource) {
  await hydrateHandoffTracker()
  const selectionKey = downloadSelectionKey(resource)
  const digest = await localDownloadIntentUrl(`${resource.tabId ?? -1}:${resourceFingerprint(resource)}`)
  const receipt = (await directOfferStore.read(DIRECT_OFFERS_STORAGE_KEY)).find(item => item.key === digest)
  const tracked = [...trackedHandoffs.values()].reverse().find(item =>
    sameTrackedHandoffTarget(item, { tabId: resource.tabId, resourceId: resource.id, selectionKey, url: resource.url, kind: resource.kind }))
  if (!receipt && !tracked) return { ok: false, error: '找不到原下载请求，请先在主程序中核对任务再重试' }
  const query = receipt ? { client_request_id: receipt.clientRequestId } : { handoff_id: tracked!.id }
  const response = await native({ op: 'handoff_status', ...query }, 2_500)
  if (!response?.ok || !response.handoff?.id) return uncertainOffer(receipt?.clientRequestId || '')
  const entry = await trackHandoff(response.handoff.id, resource, selectionKey)
  await recordHandoffStatus(entry, response.handoff, receipt?.clientRequestId)
  await persistHandoffTracker()
  if (entry.taskStatus === 'deleted') return { ok: false, error: '原任务已从主程序中删除，可以重新下载' }
  return response
}

async function requestDownload(
  resource: MediaResource,
  chain?: RequestChain,
  options: ResourceRequestOptions = {},
) {
  const effectiveTabId = firstValidDownloadIdentity(resource.tabId, options.tabId, chain?.tabId)
  const effectiveFrameId = firstValidDownloadIdentity(resource.frameId, options.frameId, chain?.frameId)
  if (effectiveTabId !== undefined && resource.tabId !== effectiveTabId) {
    resource = {
      ...resource,
      tabId: effectiveTabId,
      ...(effectiveFrameId !== undefined ? { frameId: effectiveFrameId } : {}),
    }
  }
  if (validDownloadIdentity(resource.tabId)) await browser.storage.session.remove(`download-error:${resource.tabId}`).catch(() => undefined)
  await hydrateHandoffTracker()
  const selectionKey = downloadSelectionKey(resource)
  const pending = !options.browserRequestId && [...trackedHandoffs.values()].find(item => item.tabId === resource.tabId
    && item.resourceId === resource.id && item.status === 'pending'
    && (!item.selectionKey || item.selectionKey === selectionKey))
  if (pending) {
    const previous = await native({ op: 'handoff_status', handoff_id: pending.id })
    if (!previous?.ok) throw new Error(previous?.error || '无法读取下载确认状态')
    updateTrackedHandoff(pending, previous.handoff || {})
    if (handoffTerminalStatus(pending.status)) await rememberHandoffSuppression(previous.handoff?.suppression, pending.kind ?? resource.kind)
    await persistHandoffTracker()
    if (pending.status === 'pending') return previous
  }
  const trackedTarget = {
    tabId: resource.tabId,
    resourceId: resource.id,
    selectionKey,
    url: resource.url,
    kind: resource.kind,
  }
  const key = `${resource.tabId ?? -1}:${options.browserRequestId ? `request:${options.browserRequestId}` : resourceFingerprint(resource)}`
  if (options.forceResend) {
    activeDownloadOffers.delete(key)
    const digest = await localDownloadIntentUrl(key)
    await directOfferStore.update(
      DIRECT_OFFERS_STORAGE_KEY,
      current => current.filter(item => item.key !== digest),
    ).catch(() => undefined)
    if (evictSupersededTrackedHandoffs(trackedTarget, true)) {
      await persistHandoffTracker()
    }
  }
  const active = activeDownloadOffers.get(key)
  if (active) {
    const previous = await active
    if (previous?.ownership_uncertain) {
      if (activeDownloadOffers.get(key) === active) activeDownloadOffers.delete(key)
      return requestDownload(resource, chain, options)
    }
    if (!desktopAcceptedHandoff(previous)) return previous
    const status = await native({ op: 'handoff_status', handoff_id: previous.handoff.id })
    if (!status?.ok) throw new Error(status?.error || '无法读取下载确认状态')
    if (status.handoff?.status === 'pending') return previous
    if (previous.client_request_id) {
      await directOfferStore.update(
        DIRECT_OFFERS_STORAGE_KEY,
        current => current.filter(item => item.clientRequestId !== previous.client_request_id),
      ).catch(() => undefined)
    }
    if (activeDownloadOffers.get(key) === active) activeDownloadOffers.delete(key)
    else return requestDownload(resource, chain, options)
  }
  const request = (async () => {
    // Persist only a digest and the receipt key, before sending. Worker reloads
    // must query that same offer rather than generate a second download.
    const digest = await localDownloadIntentUrl(key)
    let created = false
    const records = await directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY, current => {
      if (current.some(item => item.key === digest)) return current
      created = true
      return [...current, { key: digest, tabId: resource.tabId, clientRequestId: `download:${crypto.randomUUID()}` }]
    })
    let requestId = records.find(item => item.key === digest)!.clientRequestId
    let response: any
    const skipReadinessPing = Boolean(options.desktopReady || options.explicitUserAction)
    if (created) {
      if (!skipReadinessPing && !await desktopReadyForNewHandoff()) {
        return { ok: false, client_request_id: requestId, error: '主程序未连接，保留浏览器下载' }
      }
      if (evictSupersededTrackedHandoffs(trackedTarget, false)) {
        await persistHandoffTracker()
      }
      try {
        response = await offer(resource, chain, options, requestId)
      } catch (error) {
        // offer catches transport errors itself; a throw here precedes send.
        await directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY, current => current.filter(item => item.clientRequestId !== requestId))
        throw markPreOfferError(error)
      }
    } else {
      try {
        response = await native({ op: 'handoff_status', client_request_id: requestId }, 2_500)
      } catch {}
      if (!response?.ok) return uncertainOffer(requestId)
      if (response.handoff?.id && handoffTerminalStatus(String(response.handoff.status || ''))) {
        await rememberHandoffSuppression(response.handoff.suppression, resource.kind)
        // Stale terminal record survived SW sleep/timeout; purge and start a fresh offer.
        const staleId = requestId
        const nextId = `download:${crypto.randomUUID()}`
        requestId = nextId
        await directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY, current => [
          ...current.filter(item => item.clientRequestId !== staleId && item.key !== digest),
          { key: digest, tabId: resource.tabId, clientRequestId: nextId },
        ])
        if (!skipReadinessPing && !await desktopReadyForNewHandoff()) {
          return { ok: false, client_request_id: requestId, error: '主程序未连接，保留浏览器下载' }
        }
        if (evictSupersededTrackedHandoffs(trackedTarget, true)) {
          await persistHandoffTracker()
        }
        try {
          response = await offer(resource, chain, options, requestId)
        } catch (error) {
          await directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY, current => current.filter(item => item.clientRequestId !== requestId))
          throw markPreOfferError(error)
        }
      } else if (!response.handoff?.id) {
        // A read cannot exclude a delayed original offer. Only Core's atomic
        // admission can safely recover the same ID after journal-before-send.
        response = await offer(resource, chain, options, requestId, true)
      } else void trackHandoff(String(response.handoff.id), resource, selectionKey).catch(() => undefined)
    }
    return { ...response, client_request_id: requestId }
  })()
    .then(response => {
      if (!response?.ok) {
        if (!response?.ownership_uncertain) {
          activeDownloadOffers.delete(key)
          void directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY,
            current => current.filter(item => item.clientRequestId !== response.client_request_id)).catch(() => undefined)
        }
      } else void waitForHandoffResolution(String(response.handoff.id)).then(resolved => {
        if (resolved) {
          if (activeDownloadOffers.get(key) === request) activeDownloadOffers.delete(key)
          return directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY,
            current => current.filter(item => item.clientRequestId !== response.client_request_id))
        }
      }).catch(() => undefined)
      return response
    }, error => {
      activeDownloadOffers.delete(key)
      throw error
    })
  activeDownloadOffers.set(key, request)
  return request
}

type MediaPushResult = { ok: true; id: string } | { ok: false; error: string }

async function pushMedia(kind: MediaPushKind, resource: MediaResource): Promise<MediaPushResult> {
  if (resource.audioUrl?.trim()) {
    return { ok: false, error: SPLIT_AUDIO_PUSH_ERROR }
  }
  const pushResource = resolveMediaPushResource(resource)
  const response = await native({
    op: 'media_push',
    kind,
    request_id: `media-push-${crypto.randomUUID()}`,
    resource: await resourcePayload(pushResource, undefined, { allowUnverified: true }),
  })
  return { ok: true, id: mediaPushRequestId(response, MEDIA_PUSH_COPY[kind].label) }
}

function uncertainOffer(requestId: string) {
  return {
    ok: false, ownership_uncertain: true, client_request_id: requestId,
    error: '无法确认下载交接，已停止自动回退；请检查主程序状态，勿重复下载',
  }
}

let desktopReadinessCheck: Promise<EngineConnectionState> | undefined

async function desktopHandoffReadiness(): Promise<EngineConnectionState> {
  // 只供尚未发送的新交接使用，且必须在暂停原响应前检查；未知旧交接继续按原 ID 恢复。
  desktopReadinessCheck ??= native({ op: 'ping', interactive: true }, 1_500)
    .then(
      response => classifyEngineConnectionState(response),
      error => classifyEngineConnectionState({
        ...(error instanceof NativeHostError ? { code: error.code } : {}),
        error: errorText(error),
      }),
    )
    .finally(() => { desktopReadinessCheck = undefined })
  return desktopReadinessCheck
}

async function desktopReadyForNewHandoff(): Promise<boolean> {
  return (await desktopHandoffReadiness()) === 'online'
}

async function offer(resource: MediaResource, chain?: RequestChain, options: ResourceRequestOptions = {}, clientRequestId?: string, recovering = false) {
  // 只改写传输负载；原选择身份继续用于去重和弹窗恢复，避免同码率的不同线路串状态。
  const downloadResource = resource.manifestUrl && (resource.kind === 'hls' || resource.kind === 'dash')
    ? { ...resource, url: resource.manifestUrl } : resource
  const payload = {
    ...await resourcePayload(downloadResource, chain, options),
    // 每次下载拥有独立请求；同一 URL 的后续下载不能复用之前已接受或已拒绝的交接。
    // NativeBridge 重试复用同一负载，仍保留协议的幂等性。
    client_request_id: clientRequestId || `download:${crypto.randomUUID()}`,
  }
  let response: any
  try {
    // Older Hosts do not support recover_offer; their refusal must keep the
    // original ownership unresolved instead of replaying through old admission.
    response = await native({ op: recovering ? 'recover_offer' : 'offer', resource: payload })
  } catch (error) {
    // A local NativeBridge rejection raised before `port.postMessage` (e.g.
    // 64-entry queue full or bridge closed) proves a brand-new offer was never
    // transmitted. Rethrow so `requestDownload` purges the journal and lets the
    // browser transfer resume instead of parking forever as `uncertainOffer`.
    // Recovering an existing journal remains conservative because the original
    // offer may already have reached Core.
    if (!recovering && isDefiniteUnsentNativeError(error)) {
      throw error
    }
    response = { ok: false, transport_error: true, error: errorText(error) }
  }
  if (response?.transport_error || (recovering && !response?.ok)) {
    // Read the durable outcome; do not issue another offer or regenerate its
    // idempotency key after the transport retry budget has been exhausted.
    try {
      const recovered = await native({ op: 'handoff_status', client_request_id: payload.client_request_id }, 2_500)
      if (recovered?.ok && recovered.handoff?.id) response = recovered
    } catch {}
    if (!response?.ok) return uncertainOffer(payload.client_request_id)
  }
  const handoff = response?.handoff
  if (response?.ok && !handoff?.id) return uncertainOffer(payload.client_request_id)
  if (!response?.ok || !handoff?.id) return response
  if (handoff.presentation === 'failed' || handoff.presentation_ok === false) {
    return { ok: false, error: handoff.presentation_error || '桌面端未能打开下载确认窗口', handoff }
  }
  // Handoff creation is the acknowledgement. Presentation happens in the
  // desktop queue and must never hold the browser button at “发送中”.
  // 桌面已确认接收后，跟踪缓存写入失败不能把下载重新交还浏览器。
  void trackHandoff(String(handoff.id), resource, downloadSelectionKey(resource))
    .catch(error => console.warn('HLS Downloader handoff tracking unavailable', error))
  return response
}

async function retainUncertainBrowserDownload(item: Browser.downloads.DownloadItem, response: any, tabId?: number): Promise<void> {
  const identity = await buildFollowUpDownloadIdentity(item)
  await pausedFollowUpStore.remember({
    downloadId: item.id, handoffId: '', clientRequestId: response.client_request_id,
    phase: 'resolution', deadline: Date.now() + PAUSED_FOLLOW_UP_RECHECK_MS,
    ...identity,
  })
  schedulePausedFollowUpAccelerator(PAUSED_FOLLOW_UP_RECHECK_MS)
  await reportDownloadError(tabId ?? downloadIdentity(item).tabId, response.error)
}

async function reportDownloadError(tabId: number | undefined, reason: unknown): Promise<void> {
  if (!validDownloadIdentity(tabId)) return
  const error = reason instanceof Error ? reason.message : String(reason || '下载请求失败，请重试')
  // 受限页面无法注入提示时，下一次打开工具栏弹窗仍能看到失败原因。
  await browser.storage.session.set({ [`download-error:${tabId}`]: error }).catch(() => undefined)
  await browser.tabs.sendMessage(tabId, { type: 'download-error', error }, { frameId: 0 }).catch(() => undefined)
}

export async function refreshedDownload(downloadId: number, original: Browser.downloads.DownloadItem) {
  let determined = determinedDownloads.get(downloadId)
  if (!determined && filenameDeterminationEvent(import.meta.env.CHROME, browser.downloads as any)) {
    determined = await new Promise<Browser.downloads.DownloadItem | undefined>(resolve => {
      const timeout = setTimeout(() => {
        determinationWaiters.delete(downloadId)
        resolve(undefined)
      }, 450)
      determinationWaiters.set(downloadId, item => {
        clearTimeout(timeout)
        determinationWaiters.delete(downloadId)
        resolve(item)
      })
    })
  }
  const [current] = await browser.downloads.search({ id: downloadId })
  // The filename event precedes pause/cancel/completion. Only its filename is
  // a fallback; its old state and byte counts must not replace a fresh search.
  const refreshed = { ...original, ...(current || {}) }
  if (!refreshed.filename && determined?.filename) refreshed.filename = determined.filename
  return refreshed
}

async function removeBrowserDownload(
  item: Browser.downloads.DownloadItem,
  onlyIfStillParked = false,
  identityGuard?: Pick<PausedHandoffFollowUp, 'sourceStartedAt' | 'sourceUrlDigest' | 'sourceFilename' | 'sourceTotalBytes'>,
): Promise<boolean> {
  let current: Browser.downloads.DownloadItem | undefined
  try {
    const [found] = await browser.downloads.search({ id: item.id })
    current = found
  } catch {
    return false
  }
  if (!current) return true
  if (!await matchesBrowserDownloadGuard(current, item, identityGuard)) return true
  // Receipt lookup can outlive a browser-side resume/cancel. Recheck at the
  // cleanup boundary so an old paused snapshot cannot override that choice.
  if (onlyIfStillParked && !isParkedBrowserDownload(current)) return true
  try {
    if (browserCleanupAction(current.state) === 'remove-file') {
      if (current.exists !== false) {
        await browser.downloads.removeFile(item.id)
      }
    } else if (current.state === 'interrupted') {
      await browser.downloads.cancel(item.id).catch(() => undefined)
    } else {
      await browser.downloads.cancel(item.id)
      // 快速文件可能在 search 和 cancel 之间完成，不能先 erase 丢掉可清理的项目。
      for (let attempt = 0; attempt < 20; attempt++) {
        const [settled] = await browser.downloads.search({ id: item.id })
        if (!settled) return true
        if (!await matchesBrowserDownloadGuard(settled, item, identityGuard)) return true
        if (settled.state === 'complete') {
          if (settled.exists !== false) {
            await browser.downloads.removeFile(item.id)
          }
          break
        }
        if (settled.state === 'interrupted') break
        if (attempt === 19) return false
        await new Promise(resolve => setTimeout(resolve, 25))
      }
    }
    await browser.downloads.erase({ id: item.id })
  } catch {
    return false
  }
  return true
}

export async function completeBrowserTakeover(item: Browser.downloads.DownloadItem, handoffId: string): Promise<void> {
  // 回执已确认桌面接管；持久化清理责任与取消并行，不能让慢存储拖住浏览器副本。
  const followUp = rememberPausedHandoffFollowUp(item, handoffId)
  const removed = await removeBrowserDownload(item)
  await followUp
  if (removed) await pausedFollowUpStore.drop(handoffId)
}

function downloadRequestItem(
  item: Browser.downloads.DownloadItem,
  blobSource?: BlobSourceRecord,
): Browser.downloads.DownloadItem {
  if (!blobSource) return item
  return {
    ...item,
    url: blobSource.sourceUrl,
    finalUrl: blobSource.sourceUrl,
    referrer: blobSource.pageUrl || item.referrer,
  }
}

export async function pauseBrowserDownload(item: Browser.downloads.DownloadItem): Promise<boolean | null> {
  if (item.state === 'complete' || item.paused) return false
  if (item.state !== 'in_progress') return null
  try {
    if (import.meta.env.FIREFOX) {
      // Firefox 在网络通道尚未收到数据时暂停，会偶发变成无法恢复的 USER_CANCELED。
      // 先等原下载初始化；小文件已完成时保留它，待桌面成功后再清理。
      const deadline = Date.now() + 5_000
      while (true) {
        const [current] = await browser.downloads.search({ id: item.id })
        if (!current || current.state === 'interrupted') return null
        if (current.state === 'complete' || current.paused) return false
        if (current.bytesReceived > 0) break
        if (Date.now() >= deadline) return null
        await new Promise(resolve => setTimeout(resolve, 100))
      }
    }
    await browser.downloads.pause(item.id)
  } catch {
    // 下载项事件是快照；策略读取期间小文件可能已完成，此时 pause 会拒绝。
    // 只有实际完成的文件可以继续交接，其他暂停失败仍不能启动第二份传输。
    try {
      const [current] = await browser.downloads.search({ id: item.id })
      if (current?.state === 'complete') return false
    } catch {}
    return null
  }
  try {
    const [current] = await browser.downloads.search({ id: item.id })
    if (!current || current.state === 'interrupted' && !current.canResume) return null
    return current.state !== 'complete'
  } catch {
    // 已暂停但尚未向桌面交接，核对下载身份和取消状态后恢复浏览器下载。
    await resumeBrowserDownload(item, true)
    return null
  }
}

async function resumeBrowserDownload(
  item: Browser.downloads.DownloadItem,
  paused: boolean,
  identityGuard?: Pick<PausedHandoffFollowUp, 'sourceStartedAt' | 'sourceUrlDigest' | 'sourceFilename' | 'sourceTotalBytes'>,
): Promise<boolean> {
  if (!paused) return true
  let current: Browser.downloads.DownloadItem | undefined
  try {
    const [found] = await browser.downloads.search({ id: item.id })
    current = found
  } catch {
    return false
  }
  if (!current) return true
  if (!await matchesBrowserDownloadGuard(current, item, identityGuard)) return true
  if (current.state === 'complete' || (current.state === 'in_progress' && current.paused === false)) return true
  if (current.state === 'interrupted' && current.error === 'USER_CANCELED' && !current.canResume) return true
  // Edge/Chrome may report a just-paused response as `interrupted` while it is
  // still resumable. Refusing that state left excluded downloads and failed or
  // rejected handoffs stuck forever at 0 B.
  if (!canResumeBrowserDownload(current.state)) return false
  try {
    await browser.downloads.resume(item.id)
    return true
  } catch {
    return false
  }
}

async function rememberClickIntent(intent: DownloadClickIntent): Promise<void> {
  await clickIntentStore.remember(intent)
  console.debug('HLS Downloader received an explicit click intent')
}

async function waitForClickIntent(
  url: string,
  finalUrl = '',
  referrer = '',
  chain?: RequestChain,
  attempts = 12,
  downloadAttributeOnly = false,
  options?: { tabId?: number, frameId?: number, keepAltBypass?: boolean },
): Promise<DownloadClickIntent | undefined> {
  // The trusted pointerdown message normally precedes the network request.
  // Keep only a short MV3 wake-up grace period: a classified DownloadItem is
  // already strong evidence, so waiting seconds for a missing optional intent
  // merely delays the desktop prompt.
  const tabId = validDownloadIdentity(chain?.tabId)
    ? chain.tabId
    : (validDownloadIdentity(options?.tabId) ? options.tabId : undefined)
  const frameId = validDownloadIdentity(chain?.frameId)
    ? chain.frameId
    : (validDownloadIdentity(options?.frameId) ? options.frameId : undefined)
  const polls = Math.max(1, Math.min(12, Math.floor(attempts)))
  for (let attempt = 0; attempt < polls; attempt += 1) {
    const intent = await clickIntentStore.consume({
      url,
      finalUrl,
      referrer: referrer || chain?.pageUrl || '',
      chainUrls: chain?.urls,
      tabId,
      frameId,
      downloadAttributeOnly,
    }, { keepAltBypass: options?.keepAltBypass })
    if (intent) return intent
    if (attempt + 1 < polls) await new Promise(resolve => setTimeout(resolve, 25))
  }
  return undefined
}

function resourceMatchesContextMenuUrl(resource: MediaResource, targetUrl: string): boolean {
  if (resource.url === targetUrl) return true
  const targetFingerprint = resourceFingerprint({ kind: resource.kind, url: targetUrl })
  if (resourceFingerprint({ kind: resource.kind, url: resource.url }) === targetFingerprint) return true
  return (resource.variants || []).some(variant =>
    variant.url === targetUrl
    || resourceFingerprint({ kind: resource.kind, url: variant.url }) === targetFingerprint)
}

function matchingSplitAudioUrl(resource: MediaResource, targetUrl: string): string | null {
  const matchesUrl = (candidateUrl: string): boolean => {
    if (!candidateUrl) return false
    if (candidateUrl === targetUrl) return true
    return resourceFingerprint({ kind: resource.kind, url: candidateUrl })
      === resourceFingerprint({ kind: resource.kind, url: targetUrl })
  }
  if (matchesUrl(resource.url)) {
    const directAudio = resource.audioUrl?.trim() || ''
    return directAudio || null
  }
  const matchedVariants = (resource.variants || []).filter(variant => matchesUrl(variant.url))
  if (!matchedVariants.length) return null
  const variantAudios = matchedVariants.map(variant => (variant.audioUrl || resource.audioUrl || '').trim())
  if (variantAudios.some(audio => !audio)) return null
  const uniqueAudios = new Set(variantAudios)
  return uniqueAudios.size === 1 ? [...uniqueAudios][0] : null
}

/**
 * Look up split-audio (`audioUrl`) evidence for a direct HTTP(S) context-menu
 * Cast/TVBox click strictly scoped to the same tab, frame, current page, and
 * target URL (including recorded variants). Only a unique match contributes its
 * `audioUrl` to trigger the split-audio guard; credentials and other metadata
 * are never inherited across sites, pages, or frames.
 */
async function findContextMenuSplitAudioUrl(input: {
  tabId: number | undefined
  frameId: number
  pageUrl: string
  targetUrl: string
}): Promise<string | undefined> {
  if (!validDownloadIdentity(input.tabId)) return undefined
  if (!/^https?:\/\//i.test(input.targetUrl)) return undefined
  const clickedPageUrl = input.pageUrl.trim()
  const currentPageUrl = await topLevelPageUrl(input.tabId, clickedPageUrl)
  if (!/^https?:\/\//i.test(currentPageUrl)) return undefined
  if (clickedPageUrl && !samePageOrSiteVideo(clickedPageUrl, currentPageUrl)) return undefined
  const key = pageResourceKey(input.tabId, currentPageUrl)
  let stored: Record<string, unknown>
  try {
    stored = await browser.storage.session.get(key)
  } catch {
    return undefined
  }
  const raw = Array.isArray(stored?.[key]) ? stored[key] as MediaResource[] : []
  if (!raw.length) return undefined
  const scoped = compactResources(pruneExpiredResources(raw), 100, true).filter(item =>
    (!validDownloadIdentity(item.tabId) || item.tabId === input.tabId)
    && resourceBelongsToFrame(item, input.frameId)
    && (!item.pageUrl || samePageOrSiteVideo(item.pageUrl, currentPageUrl))
    && resourceMatchesContextMenuUrl(item, input.targetUrl),
  )
  if (scoped.length !== 1) return undefined
  const audioUrl = matchingSplitAudioUrl(scoped[0], input.targetUrl)
  return audioUrl && /^https?:\/\//i.test(audioUrl) ? audioUrl : undefined
}

let contextMenuInstallInFlight: Promise<void> | null = null

async function installContextMenus(attempt = 0): Promise<void> {
  if (attempt === 0 && contextMenuInstallInFlight) return contextMenuInstallInFlight
  const run = (async () => {
    try {
      await browser.contextMenus.removeAll()
      await Promise.all([
        browser.contextMenus.create({ id: CONTEXT_MENU_IDS.downloadLink, title: '使用 HLS Downloader 下载', contexts: ['link', 'video', 'audio'] }),
        browser.contextMenus.create({ id: CONTEXT_MENU_IDS.castLink, title: '使用 HLS Downloader 投屏媒体链接', contexts: ['link', 'video', 'audio'], visible: !dynamicContextMenus.onShown }),
        browser.contextMenus.create({ id: CONTEXT_MENU_IDS.pushTvboxLink, title: '使用 HLS Downloader 推送媒体链接到 TVBox', contexts: ['link', 'video', 'audio'], visible: !dynamicContextMenus.onShown }),
        browser.contextMenus.create({ id: CONTEXT_MENU_IDS.downloadSelection, title: '批量发送选中的链接', contexts: ['selection'] }),
        browser.contextMenus.create({ id: CONTEXT_MENU_IDS.downloadPageLinks, title: '使用 HLS Downloader 下载页面全部链接', contexts: ['page'] }),
      ])
    } catch (error) {
      // Browser updates can briefly keep the old menu registry locked. Retry
      // once after the registry is released instead of silently losing all items.
      console.warn('HLS Downloader context menu install delayed', error)
      if (attempt < 3) setTimeout(() => { void installContextMenus(attempt + 1) }, 250 * (attempt + 1))
    }
  })()
  if (attempt === 0) {
    contextMenuInstallInFlight = run.finally(() => { contextMenuInstallInFlight = null })
    return contextMenuInstallInFlight
  }
  return run
}

function responseSize(statusCode: number | undefined, contentRange: string, contentLength: string): number {
  // 206 的 Content-Length 只描述本次分段，未知总长不能按小文件或提示音处理。
  const total = contentRange.match(/\/(\d+)\s*$/)?.[1]
  return Number(total || (statusCode === 206 ? 0 : contentLength || 0))
}

function observedResponse(details: any, chain?: RequestChain) {
  if (!isMediaResponseStatus(details.statusCode) || !['GET', 'POST'].includes(String(details.method || 'GET').toUpperCase())) {
    return { disposition: '', resource: null }
  }
  const headers = details.responseHeaders || []
  const header = (name: string) => headers.find((item: any) => item.name?.toLowerCase() === name)?.value || ''
  const mimeType = header('content-type')
  const length = responseSize(details.statusCode, header('content-range'), header('content-length'))
  const disposition = header('content-disposition')
  const filename = responseFilename(disposition)
  // 附件导航和二进制导航已确定会进入下载器，不能套用被动嗅探对图片、JSON、无扩展名端点的排除规则。
  const downloadNavigation = ['main_frame', 'sub_frame'].includes(String(details.type || ''))
    && (/^\s*attachment\b/i.test(disposition) || mimeType.toLowerCase().includes('octet-stream'))
  const kind = disposition
    || mimeType.toLowerCase().includes('octet-stream')
    || isConcreteDownloadMime(mimeType)
    ? classifyDownload(details.url, mimeType, filename, disposition, downloadNavigation)
    : classifyResource(details.url, mimeType)
  if (!kind) return { disposition, resource: null }
  const resource = {
    url: details.url,
    kind,
    mimeType,
    size: length,
    filename,
    statusCode: details.statusCode,
    method: details.method,
    pageUrl: details.documentUrl || details.initiator || chain?.pageUrl || requestHeader(chain, 'referer') || '',
    tabId: details.tabId,
    frameId: details.frameId,
    requestHeaders: stripCookieHeaders(chain?.requestHeaders),
    responseIdentity: responseIdentity(header),
    evidence: [
      'response_headers',
      ...(disposition ? ['content_disposition'] : []),
      ...(chain?.requestId ? ['request_chain'] : []),
    ],
    owner: `tab:${Number(details.tabId ?? -1)}:frame:${Number(details.frameId ?? -1)}:${String(chain?.requestId || details.requestId || 'response')}`,
    confidence: disposition
      ? 0.99
      : /^video\//i.test(mimeType) || /^audio\//i.test(mimeType)
        ? 0.92
        : 0.84,
    replayContext: {
      method: String(details.method || 'GET').toUpperCase(),
      request_id: String(chain?.requestId || details.requestId || ''),
      final_url: String(chain?.finalUrl || details.url || ''),
    },
  }
  // saveResource/refreshTabBadge return the raw SessionListStore.update operation
  // (only the store's internal tail swallows errors), so a storage.session failure
  // would otherwise surface as an unhandled rejection in the service worker with
  // no caller able to log or recover from it.
  // 脚本/XHR/广告请求带附件头不是用户下载，只留给接管判断，不进媒体列表。
  if (kind === 'file' && !['main_frame', 'sub_frame'].includes(String(details.type || ''))
    && !isPlayableMediaName(filename) && !isPlayableMediaName(String(details.url).split(/[?#]/)[0])) {
    return { disposition, resource }
  }
  void saveResource(resource, details.tabId).catch(error => console.warn('HLS Downloader resource persistence failed', error))
  void inspectAdaptive(resource, details.tabId)
  void sendCapturedResource(details.tabId, resource)
  return { disposition, resource }
}

function trackedSize(chain: RequestChain | undefined): number {
  return responseSize(chain?.statusCode, responseHeader(chain, 'content-range'), responseHeader(chain, 'content-length'))
}

async function prepareEarlyBrowserTakeover(details: any, chain: RequestChain | undefined, observed: { disposition: string, resource: ObservedDownloadResource | null }) {
  if (!chain || !observed.resource) return null
  const requiresDownloadAttribute = !isEarlyDirectDownloadResponse(details, observed)
  if (requiresDownloadAttribute && (!import.meta.env.FIREFOX || !isEarlyDirectDownloadResponse(details, observed, true))) return null
  const observedResource = observed.resource
  try {
    const config = await settings()
    const resource = {
      ...observedResource,
      id: resourceId(observedResource.url),
      pageUrl: await topLevelPageUrl(Number(details.tabId), observedResource.pageUrl || chain.pageUrl),
      tabId: Number(details.tabId),
      frameId: Number(details.frameId),
      method: chain.method,
      requestHeaders: chain.requestHeaders,
      seenAt: Date.now(),
    } as MediaResource
    if (String(chain.method || '').toUpperCase() === 'POST') return null
    // Response headers are strong evidence that a navigation is a file, but
    // they are not evidence that the user asked for a download: autoplay,
    // hidden iframe preloads and direct MP4 navigations produce the same
    // headers. Bind the early offer to the same trusted click intent used by
    // the DownloadItem path so the browser is never pre-empted on a normal
    // page visit.
    const intent = await waitForClickIntent(
      resource.url,
      resource.url,
      resource.pageUrl || chain.pageUrl || '',
      chain,
      clickIntentPollsForKind(resource.kind),
      requiresDownloadAttribute,
      {
        tabId: Number(details.tabId),
        frameId: Number(details.frameId),
        keepAltBypass: Boolean(import.meta.env.CHROME),
      },
    )
    // 同源 download 属性即使响应标记 inline 也会触发下载，普通预览导航仍交给浏览器。
    if (requiresDownloadAttribute && !intent) return null
    if (intent?.altBypass) return { resource, bypass: true }
    if (!intent && earlyTakeoverRequiresClick(resource.kind, observed.disposition)) return null
    if (!shouldTakeover({
      url: resource.url,
      sourcePageUrl: resource.pageUrl,
      size: resource.size,
      mimeType: resource.mimeType,
      filename: resource.filename,
      ...config,
      ...(intent || {}),
      explicitClick: Boolean(intent),
      strongEvidence: true,
    }) || (!intent?.ctrlForce && isHandoffSuppressed(config.suppressions, resource.pageUrl || '', resource.kind))) return null
    return { resource, intent }
  } catch (error) {
    console.debug('HLS Downloader early browser takeover unavailable', error)
    return null
  }
}

function rememberEarlyBrowserTakeover(details: any, chain: RequestChain | undefined, observed: { disposition: string, resource: ObservedDownloadResource | null }): EarlyBrowserTakeover | undefined {
  if (!chain || !observed.resource || !isEarlyDirectDownloadResponse(details, observed, import.meta.env.FIREFOX)) return
  const observedResource = observed.resource
  const requestId = String(chain.requestId || details.requestId || '')
  if (!requestId) return
  const existing = earlyBrowserTakeovers.get(requestId)
  if (existing) return existing
  const promise = prepareEarlyBrowserTakeover(details, chain, observed)
  const urls = [...new Set([observedResource.url, String(details.url || '')].filter(Boolean))]
  const entry = {
    requestId,
    startedAt: Date.now(),
    urls,
    tabId: Number(details.tabId),
    frameId: Number(details.frameId),
    promise,
  }
  earlyBrowserTakeovers.set(requestId, entry)
  void promise.finally(() => {
    setTimeout(() => {
      const current = earlyBrowserTakeovers.get(requestId)
      if (current === entry) earlyBrowserTakeovers.delete(requestId)
    }, 30_000)
  })
  // Keep the map bounded on pages that repeatedly navigate through downloads.
  if (earlyBrowserTakeovers.size > 128) {
    const oldest = [...earlyBrowserTakeovers.values()]
      .sort((left, right) => left.startedAt - right.startedAt)[0]
    if (oldest) earlyBrowserTakeovers.delete(oldest.requestId)
  }
  return entry
}

async function interceptFirefoxDownload(details: any, chain: RequestChain | undefined, observed: { disposition: string, resource: ObservedDownloadResource | null }) {
  const early = rememberEarlyBrowserTakeover(details, chain, observed)
  if (!early) return undefined
  const prepared = await early.promise
  if (!prepared || prepared.bypass) return undefined
  const ctrlForce = Boolean(prepared.intent?.ctrlForce)
  let resourceCookies: ReplayCookie[] | undefined
  if (prepared.resource.kind === 'file' || prepared.resource.kind === 'media') {
    const config = await settings()
    const accelerated = await evaluateAcceleratedBrowserDownload(
      prepared.resource,
      chain,
      config,
      undefined,
      ctrlForce,
    )
    // 取消一个已经成功的 GET 后，只有确认可分段续传、满足阈值且 Cookie 一致的响应
    // 才交给 Core 多线程加速；一次性或不可重放响应继续走 onCreated 本地导入。
    if (!accelerated.accelerate) return undefined
    resourceCookies = accelerated.resourceCookies
  } else if (!ctrlForce && !await desktopReadyForNewHandoff()) {
    early.promise = Promise.resolve({ resource: prepared.resource, bypass: true })
    return undefined
  }
  try {
    const response = await requestDownload(prepared.resource, chain, {
      desktopReady: true,
      ...(ctrlForce ? { explicitUserAction: true } : {}),
      ...(resourceCookies !== undefined ? { resourceCookies } : {}),
      tabId: firstValidDownloadIdentity(prepared.resource.tabId, Number(details.tabId)),
      frameId: firstValidDownloadIdentity(prepared.resource.frameId, Number(details.frameId)),
      browserRequestId: early.requestId,
      browserDownload: {
        url: chain?.initialUrl || details.url,
        finalUrl: chain?.finalUrl || details.url,
        tabId: details.tabId,
        frameId: details.frameId,
      },
    })
    if (response?.ownership_uncertain) {
      early.promise = Promise.resolve({ ...prepared, offerAttempted: true })
      await reportDownloadError(prepared.resource.tabId, response.error)
      // Keep the original response. onCreated pauses its DownloadItem and
      // resolves the journaled offer by the same browser request identity.
      return undefined
    }
    // 阻塞原响应直到桌面确认接收，随后在 Firefox 建立 DownloadItem 之前取消。
    // 用户在桌面取消就是取消本次下载，不再启动一个浏览器副本。
    if (desktopAcceptedHandoff(response)) {
      earlyBrowserTakeovers.delete(early.requestId)
      return { cancel: true }
    }
  } catch (error) {
    console.warn('HLS Downloader response takeover unavailable', error)
  }
  // 本次已经选择浏览器回退，onCreated 不能再暂停并重复发送同一份请求。
  early.promise = Promise.resolve({ resource: prepared.resource, bypass: true })
  return undefined
}

const preparingFirefoxFileRequests = new Map<string, Promise<{ cancel: boolean } | undefined>>()

function interceptFirefoxFileRequest(details: any) {
  if (details.method !== 'GET' || !['main_frame', 'sub_frame'].includes(details.type)
    || !validDownloadIdentity(details.tabId)
    || (details.proxyInfo && details.proxyInfo.type !== 'direct')) return undefined
  const chain = requestChains.observeRequest(details)
  // An authentication retry or redirect has already reached the server. Keep
  // that browser transfer and its original response on the existing path.
  if (chain.statusCode || chain.urls.length !== 1) return undefined
  const key = `${chain.tabId}:${chain.frameId}:${details.url.split('#', 1)[0]}`
  const active = preparingFirefoxFileRequests.get(key)
  if (active) return active
  // Cover preparation as well as the journaled offer. A repeated navigation
  // must not pass through while the first request is still reading cookies.
  const pending = prepareFirefoxFileRequest(details, chain).finally(() => {
    if (preparingFirefoxFileRequests.get(key) === pending) preparingFirefoxFileRequests.delete(key)
  })
  preparingFirefoxFileRequests.set(key, pending)
  return pending
}

async function prepareFirefoxFileRequest(details: any, chain: RequestChain) {
  const directFileLink = isDirectDownloadLink(details.url, '', false)
  let intent: DownloadClickIntent | undefined
  const browserFallback = async () => {
    let knownOffer = false
    try {
      const key = `${chain.tabId}:${resourceFingerprint({ url: details.url, kind: 'file' })}`
      const active = activeDownloadOffers.get(key)
      knownOffer = Boolean(active)
      let response = active ? await active : undefined
      if (!response || response.ownership_uncertain) {
        const digest = await localDownloadIntentUrl(key)
        const stored = await browser.storage.local.get(DIRECT_OFFERS_STORAGE_KEY)
        const records = stored[DIRECT_OFFERS_STORAGE_KEY] as Array<{ key: string, clientRequestId: string }> | undefined
        const requestId = response?.client_request_id || records?.find(item => item.key === digest)?.clientRequestId
        if (!requestId) return undefined
        knownOffer = true
        try { response = await native({ op: 'handoff_status', client_request_id: requestId }, 2_500) } catch {}
        if (!response?.ok || !response.handoff?.id) {
          response = uncertainOffer(requestId)
        } else if (handoffTerminalStatus(String(response.handoff.status || ''))) {
          await directOfferStore.update(
            DIRECT_OFFERS_STORAGE_KEY,
            current => current.filter(item => item.clientRequestId !== requestId && item.key !== digest),
          ).catch(() => undefined)
          return undefined
        }
      }
      if (response.ownership_uncertain) await reportDownloadError(chain.tabId, response.error)
      return (desktopAcceptedHandoff(response) && !handoffTerminalStatus(String(response.handoff?.status || '')))
        || response.ownership_uncertain ? { cancel: true } : undefined
    } catch (error) {
      // A journal read failure is not evidence that an ordinary page belongs
      // to Core. Only hold an identified download or an existing offer.
      if (!directFileLink && !intent?.downloadAttribute && !knownOffer) return undefined
      await reportDownloadError(chain.tabId, '无法确认已有下载交接，请检查主程序后重试')
      return { cancel: true }
    }
  }
  let resource: MediaResource
  let resourceCookies: ReplayCookie[]
  try {
    const config = await settings()
    // Extensionless exports need a same-origin download attribute. Ordinary
    // navigations get one lookup, without polling or waiting for a new click.
    intent = await waitForClickIntent(details.url, details.url, chain.pageUrl, chain,
      directFileLink ? 4 : 1, !directFileLink)
    // Pointerdown/click deduplication can leave a second navigation without a
    // fresh intent. Existing ownership still applies, including after reload.
    if (!intent) return browserFallback()
    if (looksSingleUseAuthorizedDownload(details.url) || (!intent.ctrlForce && config.minimumBytes > 0)) {
      await clickIntentStore.remember(intent)
      return browserFallback()
    }
    // Generic controls can match a later response; pre-request ownership needs
    // the exact link the user chose, before the server has identified a file.
    if (pageIdentity(intent.href) !== pageIdentity(details.url)
      || !isDirectDownloadLink(details.url, intent.pageUrl, Boolean(intent.downloadAttribute))) {
      await clickIntentStore.remember(intent)
      return browserFallback()
    }
    const pageUrl = await topLevelPageUrl(chain.tabId, chain.pageUrl)
    if (!shouldTakeover({ url: details.url, sourcePageUrl: pageUrl, ...config, ...intent, explicitClick: true })
      || (!intent.ctrlForce && isHandoffSuppressed(config.suppressions, pageUrl, 'file'))) {
      await clickIntentStore.remember(intent)
      return browserFallback()
    }
    // Cookie export remains permission-gated and uses the tab's cookie store.
    // If that snapshot cannot reproduce this request, preserve the browser's
    // response instead of starting a desktop request with different credentials.
    resourceCookies = await cookieRecordsFor((await settings()).authorizedCookieHosts, details.url, pageUrl, chain.tabId, chain.frameId, true)
    if (!cookieHeadersEquivalent(requestHeader(chain, 'cookie'), cookieHeaderForUrl(resourceCookies, details.url))) {
      await clickIntentStore.remember(intent)
      return browserFallback()
    }
    resource = {
      id: resourceId(details.url), url: details.url, kind: 'file', pageUrl,
      tabId: chain.tabId, frameId: chain.frameId, method: 'GET',
      filename: intent.downloadAttribute && new URL(intent.pageUrl).origin === new URL(details.url).origin
        ? intent.filename : undefined,
      requestHeaders: chain.requestHeaders, seenAt: Date.now(),
      evidence: ['trusted_download_link', 'request_chain'], confidence: 0.99,
      replayContext: { method: 'GET', request_id: chain.requestId },
    }
  } catch (error) {
    if (intent) await clickIntentStore.remember(intent)
    console.debug('HLS Downloader pre-request takeover unavailable', error)
    return browserFallback()
  }
  try {
    // requestDownload resolves an existing journal before checking readiness
    // for a new offer. An offline desktop cannot release an uncertain offer.
    const response = await requestDownload(resource, chain, {
      allowUnverified: true,
      resourceCookies,
      tabId: chain.tabId,
      frameId: chain.frameId,
      ...(intent.ctrlForce ? { explicitUserAction: true } : {}),
    })
    if (response?.ownership_uncertain) await reportDownloadError(resource.tabId, response.error)
    if (desktopAcceptedHandoff(response) || response?.ownership_uncertain) return { cancel: true }
  } catch (error) {
    if (isPreOfferError(error)) {
      await reportDownloadError(resource.tabId, error)
      await clickIntentStore.remember({ ...intent, altBypass: true, at: Date.now() })
      return undefined
    }
    await reportDownloadError(resource.tabId, '无法确认下载交接，请检查主程序后重试')
    return { cancel: true }
  }
  // A definite refusal/offline result leaves this download with the browser.
  // Its response and DownloadItem must not prompt for the same handoff again.
  await clickIntentStore.remember({ ...intent, altBypass: true, at: Date.now() })
  return undefined
}

export default defineBackground(() => {
  browser.tabs.onUpdated.addListener((tabId, changeInfo) => {
    const previousPage = observedTabPages.get(tabId)
    const nextPage = changeInfo.url === undefined ? undefined : pageIdentity(changeInfo.url)
    if (nextPage !== undefined) observedTabPages.set(tabId, nextPage)
    // Locale/tracking replaceState on the same video (e.g. Bilibili /video/BV... -> /en/video/BV...)
    // keeps the active player and captured streams alive; migrate page-scoped storage instead of wiping.
    if (
      changeInfo.status !== 'loading'
      && nextPage
      && nextPage !== previousPage
      && changeInfo.url
      && sitePageVideoId(changeInfo.url)
      && (!previousPage || sameSiteVideoIdentity(previousPage, changeInfo.url))
    ) {
      const targetUrl = changeInfo.url
      const newKey = pageResourceKey(tabId, targetUrl)
      const tabPrefix = `resources:tab:${tabId}:page:`
      void (async () => {
        const candidateKeys = new Set<string>()
        if (previousPage && sameSiteVideoIdentity(previousPage, targetUrl)) {
          candidateKeys.add(pageResourceKey(tabId, previousPage))
        } else {
          const allSession = await browser.storage.session.get(null)
          for (const [key, value] of Object.entries(allSession)) {
            if (!key.startsWith(tabPrefix) || key === newKey || !Array.isArray(value)) continue
            if (value.some((item: any) => typeof item?.pageUrl === 'string' && sameSiteVideoIdentity(item.pageUrl, targetUrl))) {
              candidateKeys.add(key)
            }
          }
        }
        let migratedAny = false
        for (const oldKey of candidateKeys) {
          const previousItems = await resourceSessionStore.update(oldKey, raw => raw)
          if (!previousItems.length) continue
          migratedAny = true
          const migrated = await resourceSessionStore.update(newKey, current => {
            let acc = current
            for (const item of previousItems) {
              acc = mergeResources(acc, { ...item, pageUrl: targetUrl }, 100, true)
            }
            return acc
          })
          await setResourceBadge(tabId, migrated)
        }
        if (migratedAny || (previousPage && sameSiteVideoIdentity(previousPage, targetUrl))) {
          await clearTabResources(tabId, newKey)
          return
        }
        requestChains.clearTab(tabId, true)
        adaptiveInspectionPages.get(tabId)?.abort()
        adaptiveInspectionPages.delete(tabId)
        inspectedAdaptive.releasePrefix(`${tabId}:`)
        await browser.action.setBadgeText({ tabId, text: '' }).catch(() => undefined)
        await clearTabResources(tabId, newKey)
      })().catch(() => undefined)
      return
    }
    // Reloads invalidate the document even at the same URL; fragment-only
    // updates preserve it. Unknown previous URLs are invalidated conservatively.
    if (changeInfo.status === 'loading' || nextPage !== undefined && nextPage !== previousPage) {
      requestChains.clearTab(tabId, true)
      adaptiveInspectionPages.get(tabId)?.abort()
      adaptiveInspectionPages.delete(tabId)
      inspectedAdaptive.releasePrefix(`${tabId}:`)
      void browser.action.setBadgeText({ tabId, text: '' }).catch(() => undefined)
      if (changeInfo.url) {
        void clearTabResources(tabId, pageResourceKey(tabId, changeInfo.url)).catch(() => undefined)
      }
    }
  })
  browser.tabs.onActivated.addListener(activeInfo => {
    void refreshTabBadge(activeInfo.tabId).catch(error => console.warn('HLS Downloader badge refresh failed', error))
  })
  browser.tabs.onRemoved.addListener(tabId => {
    observedTabPages.delete(tabId)
    void directOfferStore.update(DIRECT_OFFERS_STORAGE_KEY,
      current => current.filter(item => item.tabId !== tabId)).catch(() => undefined)
    void browser.storage.session.remove(`download-error:${tabId}`).catch(() => undefined)
    requestChains.clearTab(tabId)
    blobSources.clearTab(tabId)
    adaptiveInspectionPages.get(tabId)?.abort()
    adaptiveInspectionPages.delete(tabId)
    inspectedAdaptive.releasePrefix(`${tabId}:`)
    void clearTabResources(tabId).catch(() => undefined)
  })
  nativeBridge = new NativeBridge(
    () => browser.runtime.connectNative(HOST) as unknown as NativePortLike,
    30_000,
  )
  takeoverSettingsSync = new TakeoverSettingsSync(
    browser.storage.local,
    message => native(message),
  )
  const subtitleBridge = new NativeBridge(() => browser.runtime.connectNative(HOST) as unknown as NativePortLike, 20_000)
  const subtitleAudioBridge = new NativeBridge(() => browser.runtime.connectNative(HOST) as unknown as NativePortLike, 20_000)
  installSubtitleBackground(async request => {
    const bridge = request.action === 'prepare_audio' ? subtitleAudioBridge : subtitleBridge
    const retryCount = request.action === 'configuration' || request.action === 'poll' ? 1 : 0
    return bridge.request({ op: 'subtitle', request, client_id: await browserClientId() }, undefined, retryCount)
  },
    async (tabId, frameId, selection) => {
      const pageUrl = await topLevelPageUrl(tabId)
      const key = pageResourceKey(tabId, pageUrl)
      const values = await resourceSessionStore.update(key, raw => compactResources(pruneExpiredResources(raw), 40, true))
      let resource = values.find(value => value.id === selection.resourceId && resourceBelongsToFrame(value, frameId))
      if (!resource || !['hls', 'dash', 'media'].includes(resource.kind) || resource.isLive === true) {
        throw new Error('尚未确认当前播放器的点播音源，请继续播放以完成识别，或关闭提前翻译')
      }
      resource = resolveSubtitleAudioSource(resource, selection)
      // 已由实际加载的播放器唯一匹配；独立解码还会验证音频，不需要下载任务的请求完成门禁。
      return resourcePayload(resource, undefined, { allowUnverified: true })
    })
  void hydrateHandoffTracker().then(() => pollTrackedHandoffs()).catch(() => undefined)
  // A suspended worker may have left paused downloads waiting on a handoff;
  // storage.local survives suspension and browser restart, so finish that work right away.
  void continuePausedHandoffFollowups().catch(() => undefined)
  void continueLocalDownloadHandoffs().catch(() => undefined)
  void pingDesktop().catch(() => undefined)
  // One recurring alarm drives everything that must survive service-worker
  // suspension: the desktop heartbeat, handoff tracking, paused-download
  // follow-ups and the inactive-tab badge expiry. Only browser.alarms reliably
  // wake a suspended worker, so no deadline may ride on setTimeout alone.
  // Firefox clamps sub-minute periods and older Chromium builds reject them.
  void createRecurringAlarm(
    browser.alarms,
    WORKER_ALARM_NAME,
    WORKER_ALARM_PERIOD_MINUTES,
    import.meta.env.FIREFOX,
  )
  browser.alarms.onAlarm.addListener(alarm => {
    if (alarm.name !== WORKER_ALARM_NAME) return
    requestChains.cleanup()
    blobSources.cleanup()
    void pingDesktop().catch(() => undefined)
    void pollTrackedHandoffs()
    void continuePausedHandoffFollowups().catch(() => undefined)
    void continueLocalDownloadHandoffs().catch(() => undefined)
    void refreshOpenTabBadgesWhenDue()
  })
  browser.runtime.onInstalled.addListener(() => {
    void installContextMenus()
  })
  // Firefox/Chromium can restore an existing service worker without emitting a
  // fresh install event. Ensure an upgrade/restart always reconstructs menus.
  void installContextMenus()

  const commandsApi = (browser as { commands?: { onCommand: { addListener: (listener: (command: string) => void) => void } } }).commands
  commandsApi?.onCommand.addListener(command => {
    if (!isSniffCurrentPageCommand(command)) return
    void browser.tabs.query({ active: true, currentWindow: true }).then(tabs => {
      const tab = tabs[0]
      if (tab?.id === undefined) return
      const dispatch = openMediaPanelCommandDispatch()
      void browser.tabs.sendMessage(tab.id, dispatch.message, dispatch.options).catch(() => undefined)
    })
  })

  void browser.storage.local.get(['enabled', 'excludedHosts']).then(applyRequestCaptureSettings).catch(() => undefined)
  browser.storage.onChanged?.addListener((changes, area) => {
    if (area !== 'local' || !('enabled' in changes || 'excludedHosts' in changes)) return
    const values: Record<string, unknown> = {}
    if ('enabled' in changes) values.enabled = changes.enabled?.newValue
    if ('excludedHosts' in changes) values.excludedHosts = changes.excludedHosts?.newValue
    applyRequestCaptureSettings(values)
  })
  const captureAllowed = (details: any) => requestCaptureAllowed([details.url, details.documentUrl, details.initiator])
  ;(browser.webRequest.onSendHeaders.addListener as any)((details: any) => {
    // An explicit empty capture is authoritative and clears earlier headers.
    requestChains.observeRequest(captureAllowed(details) ? details : { ...details, requestHeaders: [] })
  }, TRACKED_REQUEST_FILTER, requestHeaderExtraInfo(import.meta.env.CHROME))
  ;(browser.webRequest.onBeforeRequest.addListener as any)((details: any) => {
    requestChains.observeRequest(captureAllowed(details) ? details : { ...details, requestBody: {} })
  }, TRACKED_REQUEST_FILTER, ['requestBody'])
  if (import.meta.env.FIREFOX) {
    // Firefox can await a verdict with this request's headers before sending
    // HTTP data. Ordinary Chromium MV3 installations have no blocking API.
    ;(browser.webRequest.onBeforeSendHeaders.addListener as any)(interceptFirefoxFileRequest, {
      urls: ['http://*/*', 'https://*/*'], types: ['main_frame', 'sub_frame'],
    }, ['requestHeaders', 'blocking'])
  }
  browser.webRequest.onBeforeRedirect.addListener(details => {
    requestChains.observeRedirect(details as any)
  }, TRACKED_REQUEST_FILTER, ['responseHeaders'])

  // WXT 的共享类型沿用 Chromium 同步签名；Firefox 允许异步 BlockingResponse。
  ;(browser.webRequest.onHeadersReceived.addListener as any)((details: any) => {
    const chain = requestChains.observeResponse(details as any)
    const observed = observedResponse(details, chain)
    if (import.meta.env.FIREFOX && isEarlyDirectDownloadResponse(details, observed, true)) {
      return interceptFirefoxDownload(details, chain, observed)
    }
    // Chromium MV3 没有异步阻塞权限，在 onCreated 确认文件保全或媒体暂停路径。
    if (import.meta.env.CHROME) {
      rememberEarlyBrowserTakeover(details, chain, observed)
    }
    return undefined
  }, TRACKED_REQUEST_FILTER, import.meta.env.FIREFOX ? ['responseHeaders', 'blocking'] : ['responseHeaders'])
  browser.webRequest.onCompleted.addListener(details => {
    requestChains.finish(details.requestId, details.timeStamp || Date.now())
  }, TRACKED_REQUEST_FILTER)
  browser.webRequest.onErrorOccurred.addListener(details => {
    requestChains.fail(details.requestId)
  }, TRACKED_REQUEST_FILTER)

  filenameDeterminationEvent(import.meta.env.CHROME, browser.downloads as any)?.addListener((item: any, suggest: any) => {
    determinedDownloads.set(item.id, item)
    setTimeout(() => determinedDownloads.delete(item.id), 30_000)
    determinationWaiters.get(item.id)?.(item)
    suggest()
  })

  browser.downloads.onCreated.addListener(async item => {
    if (!item.url) return
    const blobSource = item.url.startsWith('blob:') ? blobSources.find(item.url) : undefined
    const originalRequest = downloadRequestItem(item, blobSource)
    const creatingExtension = String((item as any).byExtensionId || '')
    if (creatingExtension && creatingExtension !== browser.runtime.id) return
    if (item.url.startsWith('blob:') || item.url.startsWith('data:')) {
      const config = await settings()
      const sourceKey = await localDownloadIntentUrl(item.url)
      const intent = await waitForClickIntent(sourceKey, undefined, item.referrer || '', undefined, 12)
      if (intent?.altBypass) return
      if (!config.enabled && !intent?.ctrlForce) return
      if (!intent?.ctrlForce && config.minimumBytes > 0 && item.totalBytes > 0 && item.totalBytes < config.minimumBytes) {
        return
      }
      const blobOrigin = item.url.startsWith('blob:') ? new URL(item.url).origin : ''
      const resolvedTabId = intent?.tabId ?? blobSource?.tabId ?? downloadIdentity(item).tabId ?? -1
      const pageUrl = await topLevelPageUrl(resolvedTabId,
        intent?.pageUrl || blobSource?.pageUrl || item.referrer || (blobOrigin !== 'null' ? blobOrigin : ''))
      if (!pageUrl && config.excludedHosts.length && !intent?.ctrlForce) return
      const localReadiness = await desktopHandoffReadiness()
      if (localReadiness === 'host_missing' || (!intent?.ctrlForce && localReadiness === 'user_shutdown')) return
      await queueLocalBrowserDownload({
        downloadId: item.id,
        requestId: `local-file:${crypto.randomUUID()}`,
        sourceKey,
        pageUrl,
        ...(resolvedTabId >= 0 ? { tabId: resolvedTabId } : {}),
        intent,
      })
      return
    }
    console.debug('HLS Downloader observed a browser download candidate')
    let paused = false
    // Once a handoff may own the transfer, finally must leave the durable
    // paused browser fallback alone. This also covers transient status loss;
    // it does not mean Core acceptance was observed.
    let browserOwnedByHandoff = false
    try {
      const config = await settings()
      let provisionalChain = findBrowserDownloadChain(originalRequest, Date.now(), blobSource?.tabId ?? downloadIdentity(item).tabId, false)
      // 优先使用浏览器来源或唯一请求链。Chrome 缺少来源时，也不能按时间猜标签页。
      const earlyTakeover = (provisionalChain
        ? earlyBrowserTakeovers.get(provisionalChain.requestId)
        : undefined)
        ?? findEarlyBrowserTakeoverByUrl(
          [(item as any).finalUrl, item.url, originalRequest.url],
          downloadIdentity(item),
          earlyBrowserTakeovers.values(),
        )
      let prefetchedIntent: DownloadClickIntent | undefined
      if (!config.enabled) {
        const forcedEarly = earlyTakeover ? await earlyTakeover.promise : null
        if (!forcedEarly?.intent?.ctrlForce) {
          const initialIdentity = downloadIdentity(item)
          prefetchedIntent = await waitForClickIntent(
            originalRequest.url,
            (item as any).finalUrl || originalRequest.finalUrl || '',
            originalRequest.referrer || provisionalChain?.pageUrl || '',
            provisionalChain,
            2,
            false,
            {
              tabId: firstValidDownloadIdentity(blobSource?.tabId, initialIdentity.tabId),
              frameId: firstValidDownloadIdentity(blobSource?.frameId, initialIdentity.frameId),
            },
          )
          if (prefetchedIntent?.altBypass || !prefetchedIntent?.ctrlForce) {
            if (earlyTakeover) earlyBrowserTakeovers.delete(earlyTakeover.requestId)
            return
          }
        }
      }
      // 原请求可跨过 Firefox 后台重载。按浏览器 requestId 恢复已有接管，
      // 不能在用户已拒绝后仅凭相同 URL 再弹一次确认。
      await hydrateHandoffTracker()
      const originalChain = provisionalChain
      const restored = !earlyTakeover && originalChain
        ? [...trackedHandoffs.values()].find(tracked => tracked.browserRequestId === originalChain.requestId
          && tracked.tabId === originalChain.tabId)
        : undefined
      if (earlyTakeover || restored) {
        const earlyResult = await earlyTakeover?.promise
        if (earlyTakeover) earlyBrowserTakeovers.delete(earlyTakeover.requestId)
        if (earlyResult?.bypass || earlyResult?.intent?.altBypass) {
          void clickIntentStore.consume({
            url: originalRequest.url,
            finalUrl: originalRequest.finalUrl,
            referrer: originalRequest.referrer || provisionalChain?.pageUrl || '',
            chainUrls: provisionalChain?.urls,
            tabId: validDownloadIdentity(provisionalChain?.tabId) ? provisionalChain.tabId : downloadIdentity(item).tabId,
            frameId: validDownloadIdentity(provisionalChain?.frameId) ? provisionalChain.frameId : downloadIdentity(item).frameId,
          }).catch(() => undefined)
          return
        }
        if (earlyResult || restored) {
          let acceleratedOptions: Pick<ResourceRequestOptions, 'desktopReady' | 'resourceCookies'> = {}
          const itemIdentity = downloadIdentity(item)
          const earlyTabId = firstValidDownloadIdentity(earlyResult?.resource.tabId, itemIdentity.tabId, provisionalChain?.tabId)
          const earlyFrameId = firstValidDownloadIdentity(earlyResult?.resource.frameId, itemIdentity.frameId, provisionalChain?.frameId)
          const enrichedEarlyResource = earlyResult
            ? {
              ...earlyResult.resource,
              ...(earlyTabId !== undefined ? { tabId: earlyTabId } : {}),
              ...(earlyFrameId !== undefined ? { frameId: earlyFrameId } : {}),
              pageUrl: earlyResult.resource.pageUrl || provisionalChain?.pageUrl || requestHeader(provisionalChain, 'referer') || '',
              requestHeaders: earlyResult.resource.requestHeaders ?? provisionalChain?.requestHeaders,
            }
            : undefined
          if (!restored && earlyResult && enrichedEarlyResource && !earlyResult.offerAttempted) {
            const preservation = await preserveBrowserDownload(
              item, enrichedEarlyResource, earlyResult.intent, provisionalChain, config,
            )
            if (preservation.preserved) return
            if (preservation.resolvedChain) provisionalChain = preservation.resolvedChain
            acceleratedOptions = {
              ...(preservation.desktopReady ? { desktopReady: true } : {}),
              ...(preservation.resourceCookies !== undefined ? { resourceCookies: preservation.resourceCookies } : {}),
            }
          }
          const pauseResult = await pauseBrowserDownload(item)
          if (pauseResult === null) return
          paused = pauseResult
          const resolvedEarlyTabId = firstValidDownloadIdentity(enrichedEarlyResource?.tabId, itemIdentity.tabId, provisionalChain?.tabId)
          const resolvedEarlyFrameId = firstValidDownloadIdentity(enrichedEarlyResource?.frameId, itemIdentity.frameId, provisionalChain?.frameId)
          const earlyResource = enrichedEarlyResource
            ? {
              ...enrichedEarlyResource,
              ...(!enrichedEarlyResource.filename && item.filename
                ? { filename: item.filename.split(/[\\/]/).pop() || '' }
                : {}),
              ...(resolvedEarlyTabId !== undefined ? { tabId: resolvedEarlyTabId } : {}),
              ...(resolvedEarlyFrameId !== undefined ? { frameId: resolvedEarlyFrameId } : {}),
              pageUrl: enrichedEarlyResource.pageUrl || provisionalChain?.pageUrl || requestHeader(provisionalChain, 'referer') || '',
              requestHeaders: enrichedEarlyResource.requestHeaders ?? provisionalChain?.requestHeaders,
            }
            : undefined
          const response = earlyResource
            ? await requestDownload(earlyResource, provisionalChain, {
              ...acceleratedOptions,
              ...(earlyResult?.intent?.ctrlForce ? { explicitUserAction: true } : {}),
              tabId: resolvedEarlyTabId,
              frameId: resolvedEarlyFrameId,
              browserRequestId: earlyTakeover?.requestId, browserDownload: originalRequest,
            }) : undefined
          if (response?.ownership_uncertain) {
            browserOwnedByHandoff = true
            await retainUncertainBrowserDownload(item, response, earlyResource?.tabId)
            return
          }
          if (!restored && !desktopAcceptedHandoff(response)) return
          const handoffId = String(response?.handoff?.id || restored?.id || '')
          // 持久回执即为交接边界；后续取消/重试属于桌面，不再启动浏览器副本。
          browserOwnedByHandoff = true
          await completeBrowserTakeover(item, handoffId)
          if (earlyTakeover && earlyResult && response?.handoff?.id) {
            const tracked = await trackHandoff(handoffId, earlyResource ?? earlyResult.resource)
            tracked.browserRequestId = earlyTakeover.requestId
            await persistHandoffTracker()
          }
          return
        }
      }
      // 响应头已提供附件名时，无需等浏览器再次确定文件名；无名下载仍读取最终元数据。
      const classifyBrowserItem = (
        browserItem: Browser.downloads.DownloadItem,
        chain?: RequestChain,
      ) => {
        const actual = downloadRequestItem(browserItem, blobSource)
        const url = chain?.finalUrl || actual.finalUrl || actual.url
        const contentDisposition = responseHeader(chain, 'content-disposition')
        const responseName = responseFilename(contentDisposition)
        const filename = responseName || actual.filename.split(/[\\/]/).pop() || ''
        const mimeType = actual.mime || responseHeader(chain, 'content-type')
        return {
          actual,
          url,
          contentDisposition,
          filename,
          mimeType,
          kind: classifyDownload(url, mimeType, filename, contentDisposition, true),
        }
      }
      let classified = classifyBrowserItem(item, provisionalChain)
      let actualBrowser = item
      if (!item.filename && !classified.filename) {
        actualBrowser = await refreshedDownload(item.id, item)
        if (!canContinueTakeover(actualBrowser.state, paused)) return
        provisionalChain = findBrowserDownloadChain(downloadRequestItem(actualBrowser, blobSource), Date.now(), blobSource?.tabId ?? downloadIdentity(actualBrowser).tabId, false)
        classified = classifyBrowserItem(actualBrowser, provisionalChain)
      } else {
        const [current] = await browser.downloads.search({ id: item.id }).catch(() => [])
        actualBrowser = { ...item, ...(current || {}) }
        if (!canContinueTakeover(actualBrowser.state, paused)) return
      }
      if (!classified.kind) return
      const browserIdentity = downloadIdentity(actualBrowser)
      let intent = prefetchedIntent ?? await waitForClickIntent(
        classified.actual.url,
        classified.actual.finalUrl,
        classified.actual.referrer || provisionalChain?.pageUrl || '',
        provisionalChain,
        clickIntentPollsForKind(classified.kind),
        false,
        { tabId: browserIdentity.tabId, frameId: browserIdentity.frameId },
      )
      if (intent?.altBypass) return
      // 新标签页下载的点击属于父标签页，不能覆盖已确认的请求来源。
      let chain = provisionalChain ?? (intent?.tabId === undefined
        ? undefined
        : findBrowserDownloadChain(classified.actual, Date.now(), downloadIdentity(actualBrowser).tabId ?? intent.tabId, false))
      if (chain && chain !== provisionalChain) {
        classified = classifyBrowserItem(actualBrowser, chain)
        if (!classified.kind) return
      }
      const { actual, url, filename, mimeType, kind } = classified
      const size = (actual.fileSize && actual.fileSize > 0 ? actual.fileSize : 0)
        || (actual.totalBytes && actual.totalBytes > 0 ? actual.totalBytes : 0)
        || trackedSize(chain)
      const initialTabId = firstValidDownloadIdentity(chain?.tabId, blobSource?.tabId, browserIdentity.tabId)
      const initialFrameId = firstValidDownloadIdentity(chain?.frameId, blobSource?.frameId, browserIdentity.frameId)
      const pageUrl = actual.referrer || chain?.pageUrl || requestHeader(chain, 'referer')
      const sourcePageUrl = await topLevelPageUrl(initialTabId ?? -1, pageUrl)
      let resource: MediaResource = {
        id: resourceId(url), url, kind, mimeType, size, title: filename, filename,
        pageUrl: sourcePageUrl,
        tabId: initialTabId,
        frameId: initialFrameId,
        method: chain?.method,
        requestHeaders: chain?.requestHeaders,
        seenAt: Date.now(),
      }
      if (!shouldTakeover({
        url: resource.url,
        sourcePageUrl: resource.pageUrl,
        size: resource.size,
        mimeType,
        filename,
        ...config,
        ...(intent || {}),
        explicitClick: Boolean(intent),
        strongEvidence: true,
      }) || (!intent?.ctrlForce && isHandoffSuppressed(config.suppressions, resource.pageUrl || '', resource.kind))) {
        return
      }
      const preservation = await preserveBrowserDownload(actualBrowser, resource, intent, chain, config)
      if (preservation.preserved) return
      // DownloadItem 可能先于请求链到达。使用与 offer 相同的解析流程确认方法后
      // 才暂停，且把同一条链传入 offer，避免晚到的 POST 被当成 GET 路径重放。
      const resolvedChain = preservation.resolvedChain ?? (await resourceRequest(resource, chain, {
        browserDownload: classified.actual,
        tabId: browserIdentity.tabId,
        frameId: browserIdentity.frameId,
      })).chain
      if (!resolvedChain) return
      chain = resolvedChain
      const backfilledTabId = firstValidDownloadIdentity(resource.tabId, browserIdentity.tabId, resolvedChain.tabId)
      const backfilledFrameId = firstValidDownloadIdentity(resource.frameId, browserIdentity.frameId, resolvedChain.frameId)
      const backfilledPageUrl = resource.pageUrl
        || await topLevelPageUrl(backfilledTabId ?? -1, resolvedChain.pageUrl || requestHeader(resolvedChain, 'referer') || '')
      resource = {
        ...resource,
        ...(backfilledTabId !== undefined ? { tabId: backfilledTabId } : {}),
        ...(backfilledFrameId !== undefined ? { frameId: backfilledFrameId } : {}),
        ...(backfilledPageUrl ? { pageUrl: backfilledPageUrl } : {}),
        method: resource.method ?? resolvedChain.method,
        requestHeaders: resource.requestHeaders ?? resolvedChain.requestHeaders,
      }
      if (chain.method.toUpperCase() === 'POST') {
        const postReadiness = await desktopHandoffReadiness()
        if (postReadiness === 'host_missing' || (!intent?.ctrlForce && postReadiness === 'user_shutdown')) return
        // 复用本地导入，复制成功前保留浏览器源文件。
        await queueLocalBrowserDownload({
          downloadId: item.id, requestId: `local-file:${crypto.randomUUID()}`,
          sourceKey: await localDownloadIntentUrl(item.url), pageUrl: resource.pageUrl || '', intent,
          tabId: firstValidDownloadIdentity(resource.tabId, intent?.tabId, browserIdentity.tabId),
          importUrl: 'data:application/octet-stream,',
        })
        return
      }
      if (!intent?.ctrlForce && !preservation.desktopReady && !await desktopReadyForNewHandoff()) return
      const pauseResult = await pauseBrowserDownload(actualBrowser)
      if (pauseResult === null) return
      paused = pauseResult
      console.debug('HLS Downloader offering a verified browser download')
      const response = await requestDownload(resource, chain, {
        desktopReady: true,
        ...(intent?.ctrlForce ? { explicitUserAction: true } : {}),
        ...(preservation.resourceCookies !== undefined ? { resourceCookies: preservation.resourceCookies } : {}),
        tabId: backfilledTabId,
        frameId: backfilledFrameId,
        browserRequestId: chain.requestId,
        browserDownload: classified.actual,
      })
      if (response?.ownership_uncertain) {
        browserOwnedByHandoff = true
        await retainUncertainBrowserDownload(actualBrowser, response, resource.tabId)
        return
      }
      if (!desktopAcceptedHandoff(response)) throw new Error(response?.error || 'desktop rejected')
      const handoffId = String(response.handoff.id)
      browserOwnedByHandoff = true
      await completeBrowserTakeover(actualBrowser, handoffId)
    } catch (error) {
      console.warn('HLS Downloader browser handoff failed', error)
    } finally {
      determinedDownloads.delete(item.id)
      determinationWaiters.delete(item.id)
      await resumeBrowserDownload(item, paused && !browserOwnedByHandoff)
    }
  })

  browser.downloads.onChanged.addListener(change => {
    if (change.state?.current === 'complete' || change.state?.current === 'interrupted') {
      void continueLocalDownloadHandoffs(change.id).catch(() => undefined)
    }
  })

  browser.contextMenus.onClicked.addListener((info, tab) => {
    const frameId = Number((info as any).frameId)
    if (info.menuItemId === CONTEXT_MENU_IDS.downloadSelection) {
      if (tab?.id !== undefined) {
        void browser.tabs.sendMessage(tab.id, { type: 'collect-selection' },
          Number.isInteger(frameId) && frameId >= 0 ? { frameId } : undefined)
          .catch(error => reportDownloadError(tab.id!, `无法读取选中的链接：${errorText(error)}`))
      }
      return
    }
    if (info.menuItemId === CONTEXT_MENU_IDS.downloadPageLinks) {
      if (tab?.id !== undefined) {
        const pageUrl = String((info as { pageUrl?: string }).pageUrl || tab.url || '')
        if (!canHarvestPageLinks(pageUrl)) return
        const targetFrameId = Number.isInteger(frameId) && frameId >= 0 ? frameId : 0
        void browser.tabs.sendMessage(tab.id, { type: 'collect-page-links' }, { frameId: targetFrameId })
          .catch(error => {
            if (targetFrameId > 0) {
              return browser.tabs.sendMessage(tab.id!, { type: 'collect-page-links' }, { frameId: 0 })
            }
            throw error
          })
          .catch(error => reportDownloadError(tab.id!, `无法扫描页面全部链接：${errorText(error)}`))
      }
      return
    }
    const capabilities = contextMenuCapabilities(info)
    const url = capabilities.url
    if (!url) return
    const isCast = info.menuItemId === CONTEXT_MENU_IDS.castLink
    const mediaAction = isCast || info.menuItemId === CONTEXT_MENU_IDS.pushTvboxLink
    if (mediaAction && !capabilities.media) return
    const kind = classifyResource(url)
      || ((info.mediaType === 'video' || info.mediaType === 'audio') ? classifyPlaybackSource(url) : null)
      || (info.menuItemId === CONTEXT_MENU_IDS.downloadLink && /^https?:/i.test(url) ? 'file' : null)
    if (!kind || /^blob:/i.test(url)) {
      // MSE players expose only a blob: URL in the browser context menu. It is
      // not a downloadable origin; open the correlated player panel instead
      // of mislabelling it as a file task.
      if (tab?.id !== undefined) {
        void browser.tabs.sendMessage(
          tab.id,
          { type: 'open-media-panel' },
          Number.isInteger(frameId) && frameId >= 0 ? { frameId } : undefined,
        ).catch(() => undefined)
      }
      return
    }
    const resource = {
      id: resourceId(url), url, kind, pageUrl: info.frameUrl || tab?.url, title: tab?.title, tabId: tab?.id,
      frameId: Number.isInteger(frameId) && frameId >= 0 ? frameId : 0,
      seenAt: Date.now(), evidence: ['context_menu'], owner: 'context-menu', confidence: 0.99,
      replayContext: { method: 'GET', page_url: String(tab?.url || '') },
    }
    if (mediaAction) {
      void (async () => {
        const splitAudioUrl = await findContextMenuSplitAudioUrl({
          tabId: tab?.id,
          frameId: resource.frameId,
          pageUrl: String((info as { pageUrl?: string }).pageUrl || tab?.url || ''),
          targetUrl: url,
        })
        const targetResource = splitAudioUrl ? { ...resource, audioUrl: splitAudioUrl } : resource
        const response = await pushMedia(isCast ? 'cast' : 'tvbox', targetResource)
        if (!response.ok) return reportDownloadError(tab?.id, response.error)
      })().catch(error => console.warn(
        isCast ? 'HLS Downloader context cast failed' : 'HLS Downloader context TVBox push failed',
        error,
      ))
      return
    }
    // Choosing the extension's context-menu command is already an explicit
    // confirmation, just like the popup and in-player Download buttons.
    // Send offer directly so NativeHost clears user-shutdown.marker and wakes Core.
    void requestDownload(resource, undefined, { allowUnverified: true, explicitUserAction: true })
      .then(response => {
        if (!response?.ok) return reportDownloadError(tab?.id, response?.error || '桌面端未接受下载请求')
      })
      .catch(error => reportDownloadError(tab?.id, error))
  })

  dynamicContextMenus.onShown?.addListener(info => {
    const capabilities = contextMenuCapabilities(info)
    void Promise.all([
      browser.contextMenus.update(CONTEXT_MENU_IDS.downloadLink, { enabled: capabilities.download }),
      browser.contextMenus.update(CONTEXT_MENU_IDS.castLink, { visible: capabilities.media, enabled: capabilities.media }),
      browser.contextMenus.update(CONTEXT_MENU_IDS.pushTvboxLink, { visible: capabilities.media, enabled: capabilities.media }),
      browser.contextMenus.update(CONTEXT_MENU_IDS.downloadPageLinks, { enabled: canHarvestPageLinks(info.pageUrl) }),
    ]).then(() => dynamicContextMenus.refresh?.()).catch(error => {
      console.warn('HLS Downloader context menu refresh failed', error)
    })
  })

  browser.runtime.onMessage.addListener((message, sender, sendResponse) => {
    if (message?.type === 'intercept-local-export' || message?.type === 'check-local-export') {
      const fallback = { browserFallback: true }
      const tabId = sender.tab?.id
      void (async () => {
        if (!validDownloadIdentity(tabId) || !sender.url || !/^https?:/i.test(sender.url)) return fallback
        const requestId = message.requestId
        if (typeof requestId !== 'string' || !/^export:[a-f0-9]{32}$/.test(requestId)) return fallback
        const checkReceipt = async (refused: boolean) => {
          const receipt = await native({ op: 'handoff_status', client_request_id: requestId }, 2_500).catch(() => null)
          if (desktopAcceptedHandoff(receipt)) return { ok: true }
          if (refused && receipt?.ok && !receipt.handoff) return fallback
          const uncertain = uncertainOffer(requestId)
          void reportDownloadError(tabId, uncertain.error)
          return uncertain
        }
        if (message.type === 'check-local-export') return checkReceipt(false)
        const { url, encoded, size, filename, mimeType } = message
        if (typeof url !== 'string' || typeof encoded !== 'string' || typeof filename !== 'string'
          || !Number.isSafeInteger(size) || size < 0 || size > MAX_EXPORT_BYTES
          || encoded.length !== Math.ceil(size / 3) * 4
          || !(url === 'data:application/octet-stream,'
            || (url.startsWith('blob:') && new URL(url).origin === new URL(sender.url).origin))) return fallback
        const pageUrl = await topLevelPageUrl(tabId, sender.url)
        const ctrlForce = message.ctrlForce === true
        const config = await settings()
        if (!shouldTakeover({ ...config, url, sourcePageUrl: pageUrl, size, ctrlForce, explicitClick: true,
          localBrowserDownload: true }) || (!ctrlForce && (size < config.minimumBytes
          || isHandoffSuppressed(config.suppressions, pageUrl, 'file')))) return fallback
        const ping = await native({ op: 'ping', interactive: true }, 1_500)
        if (!ping?.ok || !(ping.inline_export_max_bytes > 0 && size <= ping.inline_export_max_bytes)
          || (!ctrlForce && (ping.takeover_enabled === false || size < ping.takeover_minimum_bytes))) return fallback
        let response
        try {
          response = await native({
            op: 'offer_local_file', export_base64: encoded, explicit_user_action: ctrlForce,
            resource: { url, filename: filename || 'download', size, mime_type: mimeType,
              resource_kind: 'file', source_page_url: pageUrl, client_request_id: requestId,
              evidence: ['browser_inline_export'] },
          })
        } catch (error) {
          if (isDefiniteUnsentNativeError(error)) return fallback
        }
        if (desktopAcceptedHandoff(response)) return { ok: true }
        // Even a failed presenter launch may follow a durable admission.
        return checkReceipt(response?.ok === false && !response.transport_error && !response.handoff?.id)
      })().then(sendResponse, () => sendResponse(fallback))
      return true
    }
    if (message?.type === 'intercept-download-link') {
      const href = String(message.href || '')
      const pageUrl = String(sender.url || sender.tab?.url || '')
      const tabId = sender.tab?.id
      const ctrlForce = Boolean(message.ctrlForce)
      void (async () => {
        const config = await settings()
        const topPageUrl = validDownloadIdentity(tabId)
          ? await topLevelPageUrl(tabId, pageUrl)
          : pageUrl
        if (!validDownloadIdentity(tabId)
          || (!ctrlForce && config.minimumBytes > 0)
          || !isDirectDownloadLink(href, pageUrl, Boolean(message.downloadAttribute))
          || !shouldTakeover({ url: href, sourcePageUrl: topPageUrl, ...config, ctrlForce, explicitClick: true })
          || (!ctrlForce && isHandoffSuppressed(config.suppressions, topPageUrl, 'file'))) {
          return { ok: false, browserFallback: true }
        }
        // Only check cookies that would actually be sent to `href` (not unrelated
        // `topPageUrl` cookies when `href` points to a cookie-free CDN host).
        if (!cookiePermissionAllows(href, topPageUrl, config.authorizedCookieHosts)
          && await tabHasCookiesForUrl(href, topPageUrl, tabId, sender.frameId ?? 0)) {
          void recordCookieDowngradedHost(href, topPageUrl)
          const cookieReadiness = await desktopHandoffReadiness()
          if (cookieReadiness === 'host_missing' || (!ctrlForce && cookieReadiness === 'user_shutdown')) {
            return { ok: false, browserFallback: true }
          }
          return { ok: false, browserFallback: true, preserveLocal: true }
        }
        await clickIntentStore.consume({ url: href, referrer: pageUrl, tabId })
        const resource: MediaResource = {
          id: resourceId(href), url: href, kind: 'file', pageUrl: topPageUrl, tabId,
          frameId: sender.frameId ?? 0, filename: String(message.filename || ''),
          method: 'GET', seenAt: Date.now(), evidence: ['trusted_download_link'], confidence: 0.99,
          replayContext: { method: 'GET', page_url: topPageUrl },
        }
        try {
          const response = await requestDownload(resource, undefined, {
            allowUnverified: true,
            tabId,
            frameId: sender.frameId ?? 0,
            ...(ctrlForce ? { explicitUserAction: true } : {}),
          })
          if (response?.ownership_uncertain) await reportDownloadError(tabId, response.error)
          return { ...response, browserFallback: !desktopAcceptedHandoff(response) && !response?.ownership_uncertain }
        } catch (error) {
          await reportDownloadError(tabId, error)
          return { ok: false, browserFallback: isPreOfferError(error), error: errorText(error) }
        }
      })().then(sendResponse, error => sendResponse({ ok: false, browserFallback: true, error: errorText(error) }))
      return true
    }
    if (message?.type === 'blob-source') {
      const tabId = Number(sender.tab?.id ?? -1)
      if (tabId >= 0) {
        blobSources.remember({
          blobUrl: String(message.blobUrl || ''),
          sourceUrl: String(message.sourceUrl || ''),
          tabId,
          frameId: Number(sender.frameId ?? -1),
          pageUrl: String(message.pageUrl || sender.url || sender.tab?.url || ''),
        })
      }
      return
    }
    if (import.meta.env.FIREFOX && message?.type === 'scripted-download-target') {
      void clickIntentStore.bindDownloadTarget({
        href: String(message.href || ''), filename: String(message.filename || ''),
        pageUrl: String(message.pageUrl || ''), tabId: sender.tab?.id, frameId: sender.frameId,
      }).then(() => sendResponse({ ok: true }), () => sendResponse({ ok: false }))
      return true
    }
    if (message?.type === 'click-intent') {
      // Keep the MV3 worker alive until the intent is durable. Without an
      // asynchronous response, Chrome may suspend the worker between the
      // click and downloads.onCreated, which makes normal file downloads look
      // unrelated and leaves them in the browser.
      void rememberClickIntent({
        href: String(message.href || ''),
        pageUrl: String(message.pageUrl || sender.tab?.url || ''),
        altBypass: Boolean(message.altBypass),
        ctrlForce: Boolean(message.ctrlForce),
        generic: Boolean(message.generic),
        tabId: sender.tab?.id,
        frameId: sender.frameId,
        opensNewTab: Boolean(message.opensNewTab),
        controlHint: Boolean(message.controlHint),
        downloadAttribute: Boolean(message.downloadAttribute),
        filename: String(message.filename || ''),
        at: Date.now(),
      })
        .then(() => sendResponse({ ok: true }))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    // 跨域播放器的文档可能没有标题，使用浏览器提供的所属标签页标题。
    const playbackTitle = (resource: MediaResource) => {
      const title = sender.tab?.title?.trim()
      return title && resource.evidence?.includes('current_src')
        && isGenericMediaName(resource.filename) && isGenericMediaName(resource.title)
        ? title : resource.title
    }
    if (message?.type === 'resource') {
      const observedIdentity = responseIdentity(name => message.resource.responseIdentity?.[name])
      const hasIdentity = Object.keys(observedIdentity).length > 0
      const resolved = hasIdentity
        ? requestChains.resolve({
          url: message.resource.url, referrer: sender.url, frameId: sender.frameId,
          responseIdentity: observedIdentity,
        }, Date.now(), sender.tab?.id, true)
        : { kind: 'none' as const }
      const { requestHeaders: _untrustedHeaders, ...restResource } = message.resource
      const resource = {
        ...restResource,
        title: playbackTitle(message.resource),
        // Observations belong to the sending frame, never a payload-selected one.
        pageUrl: sender.url || sender.tab?.url || '',
        tabId: sender.tab?.id ?? -1,
        frameId: sender.frameId ?? -1,
        responseIdentity: observedIdentity,
        ...(resolved.kind === 'found' ? {
          requestHeaders: stripCookieHeaders(resolved.chain.requestHeaders),
          statusCode: resolved.chain.statusCode,
          method: resolved.chain.method,
          replayContext: { ...(message.resource.replayContext || {}), request_id: resolved.chain.requestId },
        } : resolved.kind === 'ambiguous' ? {
          requestHeaders: {},
          statusCode: undefined,
          method: undefined,
          replayContext: { ...(message.resource.replayContext || {}), request_id: '' },
        } : {}),
      }
      void saveResource(resource, sender.tab?.id ?? -1)
        .then(() => sendResponse({ ok: true }))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      if (resolved.kind !== 'ambiguous' && isSafeInspectionTarget(resource.url, resource.pageUrl)) {
        void inspectAdaptive(resource, sender.tab?.id ?? -1)
      }
      return true
    }
    const resolveTrustedActionResource = async (raw: any, pageSender: boolean): Promise<MediaResource> => {
      const base = {
        ...(pageSender ? stripHeadersForRenderer(raw) : raw),
        title: playbackTitle(raw),
        pageUrl: raw.pageUrl || sender.url || sender.tab?.url || '',
        tabId: firstValidDownloadIdentity(raw.tabId, sender.tab?.id),
        frameId: firstValidDownloadIdentity(raw.frameId, sender.frameId),
      } as MediaResource
      if (!pageSender || !base.url || base.tabId === undefined || base.tabId < 0
        || !requestCaptureAllowed([base.url, base.pageUrl])) {
        return base
      }
      try {
        const key = pageResourceKey(base.tabId, await topLevelPageUrl(base.tabId, base.pageUrl || ''))
        const stored = await resourceSessionStore.read(key)
        const targetOrigin = new URL(base.url).origin
        const match = stored.find(item => {
          if (item.id === base.id || item.url === base.url || (base.manifestUrl && item.url === base.manifestUrl)) {
            try { return new URL(item.url).origin === targetOrigin } catch { return false }
          }
          return false
        })
        if (match?.requestHeaders) {
          base.requestHeaders = stripCookieHeaders(match.requestHeaders)
        }
      } catch {
        // Fallback to requestChains / basic headers.
      }
      return base
    }
    if (message?.type === 'download-now') {
      const pageSender = /^https?:\/\//i.test(String(sender.url || ''))
      // 插件加载前已播放或命中缓存的媒体可能没有响应链；用户主动点击仍应直接交给 NativeHost 冷启动/唤醒 Core。
      void resolveTrustedActionResource(message.resource, pageSender)
        .then(resource => message.recheck ? recheckDownload(resource) : requestDownload(resource, undefined, {
          allowUnverified: true,
          explicitUserAction: true,
          ...(message.forceResend ? { forceResend: true } : {}),
        }))
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, ownership_uncertain: Boolean(message.recheck), error: errorText(error) }))
      return true
    }
    if (message?.type === 'download-batch') {
      const rawItems = Array.isArray(message.resources) ? message.resources.slice(0, 200) : []
      const forceResend = Boolean(message.forceResend)
      const pageSender = /^https?:\/\//i.test(String(sender.url || ''))
      // 整批下载在 MV3 后台服务线程内串行派发；即使第 1 项弹出桌面确认窗口导致浏览器 Popup 自动收起，后续第 2..N 项仍完整送达。
      void (async () => {
        const results: Array<{
          id: string
          selectionKey: string
          ok: boolean
          handoff?: unknown
          ownership_uncertain?: boolean
          error?: string
        }> = []
        let sentCount = 0
        let failedCount = 0
        let firstError = ''
        for (const rawItem of rawItems) {
          if (!rawItem || typeof rawItem !== 'object' || !rawItem.url) continue
          const resource = await resolveTrustedActionResource(rawItem, pageSender)
          const selectionKey = downloadSelectionKey(resource)
          try {
            const response = await requestDownload(resource, undefined, {
              allowUnverified: true,
              explicitUserAction: true,
              ...(forceResend ? { forceResend: true } : {}),
            })
            if (response?.ok) {
              sentCount += 1
              results.push({ id: resource.id, selectionKey, ok: true, handoff: response.handoff })
            } else {
              failedCount += 1
              const errMsg = String(response?.error || '桌面端未接受下载请求')
              if (!firstError) firstError = errMsg
              results.push({
                id: resource.id,
                selectionKey,
                ok: false,
                ownership_uncertain: Boolean(response?.ownership_uncertain),
                error: errMsg,
              })
            }
          } catch (error) {
            failedCount += 1
            const errMsg = errorText(error) || '发送到桌面端失败'
            if (!firstError) firstError = errMsg
            results.push({ id: resource.id, selectionKey, ok: false, error: errMsg })
          }
        }
        return {
          ok: failedCount === 0 && sentCount > 0,
          sentCount,
          failedCount,
          ...(firstError ? { error: firstError } : {}),
          results,
        }
      })()
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, sentCount: 0, failedCount: rawItems.length, error: errorText(error), results: [] }))
      return true
    }
    if (message?.type === 'handoff-status') {
      void native({ op: 'handoff_status', handoff_id: String(message.handoffId || '') }, 2_500)
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    if (message?.type === 'restore-site-prompts') {
      if (!sender.url?.startsWith(browser.runtime.getURL('')) || !message.host) return false
      void suppressionStore.update(HANDOFF_SUPPRESSION_STORAGE_KEY, current =>
        normalizeHandoffSuppressions(current).filter(rule => rule.host !== message.host))
        .then(() => sendResponse({ ok: true }))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    if (message?.type === 'download-states') {
      // 弹窗重开时按交接 ID 恢复每个资源的真实状态（优先返回活跃/最新交接，避免旧取消/失败覆盖重试）。
      // 已完成的任务也可能在桌面被删除。仅在打开弹窗时回查，且不延长原保留时间。
      if (sender.tab) return false
      const tabId = Number(message.tabId ?? -1)
      void (async () => {
        await hydrateHandoffTracker()
        const now = Date.now()
        pruneTrackedHandoffs(now)
        const staleAccepted = [...trackedHandoffs.values()]
          .filter(item => item.tabId === tabId && needsTaskRefresh(item))
          .sort((left, right) => Number(isCompletedTask(left)) - Number(isCompletedTask(right))
            || left.checkedAt - right.checkedAt)
        // Native Host 串行处理。共享刷新预算，优先查询上次没轮到的任务。
        let changed = false
        for (const item of staleAccepted) {
          const remaining = now + 1_500 - Date.now()
          if (!nativeBridge || remaining <= 0) break
          if (trackedHandoffs.get(item.id) !== item || item.checkedAt > now - 1_000) continue
          if (isCompletedTask(item)) item.completedAt ??= item.checkedAt || now
          // 单条失败也要轮到后续记录，保留最后一次来自 Core 的任务状态。
          item.checkedAt = Date.now()
          changed = true
          try {
            const response = await native({ op: 'handoff_status', handoff_id: item.id }, remaining)
            if (response?.ok && response.handoff?.id === item.id) {
              updateTrackedHandoff(item, response.handoff)
            }
          } catch {
            // Core 离线时保留已有缓存状态，不误判失败。
            break
          }
        }
        if (changed) await persistHandoffTracker()
        return [...trackedHandoffs.values()]
          .filter(item => item.tabId === tabId && item.taskStatus !== 'deleted')
          .map((item, order) => ({ item, order }))
          .sort((left, right) =>
            trackedHandoffPriority(right.item) - trackedHandoffPriority(left.item)
            || right.order - left.order)
          .map(({ item }) => ({ ...item }))
      })().then(sendResponse).catch(() => sendResponse([]))
      return true
    }
    if (message?.type === 'local-download-progress') {
      // Only the extension popup may query this page-scoped, non-secret projection.
      if (sender.tab || sender.url && !sender.url.startsWith(browser.runtime.getURL(''))) return false
      const tabId = Number(message.tabId ?? -1)
      void (async () => {
        await hydrateLocalDownloads()
        const now = Date.now()
        let expiredAny = false
        for (const [id, record] of localDownloadHandoffs) {
          if (isLocalDownloadHandoffExpired(record, now)) {
            localDownloadHandoffs.delete(id)
            expiredAny = true
          }
        }
        if (expiredAny) await persistLocalDownloads().catch(() => undefined)
        const tab = tabId >= 0 ? await browser.tabs.get(tabId).catch(() => undefined) : undefined
        const records = [...localDownloadHandoffs.values()].filter(record => record.tabId === tabId
          || (record.tabId == null || record.tabId < 0) && record.pageUrl && record.pageUrl === tab?.url)
        return Promise.all(records.map(async record => {
          const item = await findLocalBrowserDownload(record).catch(() => undefined)
          return {
            id: record.requestId,
            filename: item?.filename?.split(/[\\/]/).pop() || '浏览器下载',
            bytesReceived: Math.max(0, item?.bytesReceived ?? 0),
            totalBytes: Math.max(0, item?.totalBytes ?? 0),
            state: !item ? 'recovering' : item.state === 'interrupted' ? 'interrupted'
              : item.state === 'complete' ? 'importing' : item.paused ? 'paused' : 'receiving',
          }
        }))
      })().then(sendResponse).catch(() => sendResponse([]))
      return true
    }
    if (message?.type === 'list') {
      const tabId = Number(message.tabId ?? sender.tab?.id ?? -1)
      // Content scripts run in every frame, while the session cache is kept
      // page-scoped so the popup can aggregate all players.  A frame overlay
      // must receive only its own observations; otherwise two same-page MSE
      // players (especially in cross-origin iframes) can exchange manifests
      // and show a download button for the wrong video.  Extension pages such
      // as the popup do not have an http(s) sender URL, so they keep the
      // aggregate view. The top-frame tab panel explicitly requests it too.
      const pageSender = /^https?:\/\//i.test(String(sender.url || ''))
      const senderFrameId = pageSender && Number.isInteger(Number(sender.frameId))
        ? Number(sender.frameId)
        : -1
      const aggregateTab = shouldAggregateTabMedia(message.scope, senderFrameId)
      void topLevelPageUrl(tabId, String(message.pageUrl || ''))
        .then(pageUrl => pageResourceKey(tabId, pageUrl))
        .then(key => resourceSessionStore.update(key, raw => compactResources(pruneExpiredResources(raw), 40, true)).then(async cleaned => {
          // Never write the frame-filtered view back to the page cache: doing
          // so would erase sibling iframe resources just because one frame
          // opened its panel first.
          const scoped = senderFrameId >= 0 && !aggregateTab
            ? cleaned.filter(resource => resourceBelongsToFrame(resource, senderFrameId))
            : cleaned
          const visible = senderFrameId >= 0 && !aggregateTab ? compactResources(scoped, 40, true) : compactResources(cleaned, 40)
          // The toolbar badge is tab-wide. An iframe asking for its scoped
          // overlay list must never overwrite that badge with only its own
          // candidates (or clear resources found by a sibling/top frame).
          await setResourceBadge(tabId, cleaned)
          sendResponse(pageSender ? visible.map(stripHeadersForRenderer) : visible)
        }))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    if (message?.type === 'ping') {
      void pingDesktop()
        .then(response => sendResponse(response))
        .catch(error => {
          const code = nativeErrorCode(error)
          sendResponse({
            ok: false,
            ...(code ? { code, error_code: code } : {}),
            reconnecting: lastDesktopPingAt > 0 && Date.now() - lastDesktopPingAt < 90_000,
            error: errorText(error),
          })
        })
      return true
    }
    if (message?.type === 'set-takeover-settings') {
      const update = {
        ...(typeof message.enabled === 'boolean' ? { enabled: message.enabled } : {}),
        ...(Number.isFinite(Number(message.minimumBytes)) ? { minimumBytes: Number(message.minimumBytes) } : {}),
        ...(typeof message.quickDownloadEnabled === 'boolean' ? { quickDownloadEnabled: message.quickDownloadEnabled } : {}),
        ...(typeof message.speedLimitEnabled === 'boolean' ? { speedLimitEnabled: message.speedLimitEnabled } : {}),
      }
      void (takeoverSettingsSync
        ? takeoverSettingsSync.queue(update)
        : Promise.reject(new Error('接管设置同步尚未初始化')))
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    if (message?.type === 'push-to-tv' || message?.type === 'cast-to-device') {
      const pageSender = /^https?:\/\//i.test(String(sender.url || ''))
      void resolveTrustedActionResource(message.resource, pageSender)
        .then(resource => pushMedia(message.type === 'push-to-tv' ? 'tvbox' : 'cast', resource))
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    if (message?.type === 'media-push-status') {
      void native({ op: 'media_push_status', request_id: String(message.requestId || '') })
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, error: errorText(error) }))
      return true
    }
    if (message?.type === 'activate') {
      // 只请求启动并返回启动编号及 Core 事件序号；“已打开”由 workbench-status 的就绪回执确认。
      void native({ op: 'activate' }, 12_000)
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, code: nativeErrorCode(error), error: errorText(error) }))
      return true
    }
    if (message?.type === 'workbench-status') {
      void native({ op: 'workbench_status', launch_id: message.launchId, since_sequence: message.sinceSequence, wait_ms: 0 }, 4_000)
        .then(response => sendResponse(response))
        .catch(error => sendResponse({ ok: false, code: nativeErrorCode(error), error: errorText(error) }))
      return true
    }
  })
})
