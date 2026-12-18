import { DOWNLOAD_CONTROL_WINDOW_MS, isAuthenticationNavigation, isLikelyDownloadUrl } from './clickIntent'
import { isCommonMediaStreamUrl, isMseMediaSliceUrl } from './manifestSniff'
import { httpOrigin } from './requestChain'
import { isYouTubeManifestUrl, sameSiteVideoIdentity, youtubePageVideoId } from './siteManifest'
import { removeRawQueryParameters } from './urlQuery'

export type ResourceKind = 'hls' | 'dash' | 'media' | 'file'

export interface MediaVariant {
  url: string
  variantId?: string
  width?: number
  height?: number
  bandwidth?: number
  quality?: string
  audioUrl?: string
}

export interface MediaResource {
  id: string
  url: string
  kind: ResourceKind
  mimeType?: string
  audioUrl?: string
  size?: number
  /** Estimated bytes for an adaptive stream when a manifest exposes duration + bitrate. */
  estimatedSize?: number
  pageUrl?: string
  title?: string
  filename?: string
  tabId?: number
  frameId?: number
  statusCode?: number
  method?: string
  requestHeaders?: Record<string, string>
  /** Non-secret headers observed alongside a page-read response body. */
  responseIdentity?: Record<string, string>
  /** Explain why this URL is a candidate; values are bounded, non-secret labels. */
  evidence?: string[]
  /** Stable local owner bucket (page, media-element, MSE, DownloadItem, etc.). */
  owner?: string
  /** 0..1 confidence for diagnostics and candidate ordering. */
  confidence?: number
  /** Non-secret replay metadata; credentials stay in request_contexts. */
  replayContext?: Record<string, string>
  width?: number
  height?: number
  bandwidth?: number
  quality?: string
  duration?: number
  /** True/false only after an adaptive media playlist was actually parsed. */
  isLive?: boolean
  /** Strong signal for LL-HLS (PART/SERVER-CONTROL) rather than a short event. */
  lowLatencyLive?: boolean
  /** The inspected live window currently exposes only LL-HLS partial segments. */
  partOnlyLive?: boolean
  /** True when adaptive manifest declares Widevine / PlayReady / FairPlay / SAMPLE-AES DRM. */
  drmProtected?: boolean
  /** Distinguishes verified manifest metadata from URL/MIME-only detection. */
  inspected?: boolean
  manifestType?: 'master' | 'media'
  variants?: MediaVariant[]
  /** Selected adaptive rendition keeps its master for audio/subtitle discovery. */
  manifestUrl?: string
  preferredBandwidth?: number
  preferredHeight?: number
  preferredVariantId?: string
  /** Child rendition playlists owned by a master (audio, subtitles, alternate video). */
  renditionUrls?: string[]
  audioTracks?: MediaAudioTrack[]
  /** Recent media/init URLs parsed from the manifest for concrete MSE ownership. */
  playbackUrls?: string[]
  playbackUrlHashes?: string[]
  /** DASH SegmentTemplate URLs where `*` represents Number/Time/Bandwidth. */
  playbackPatterns?: string[]
  seenAt: number
}

export interface MediaAudioTrack { label: string; language: string; url?: string; default?: boolean }

export function boundedConfidence(value: unknown, fallback = 0): number {
  const numeric = Number(value)
  if (!Number.isFinite(numeric)) return Math.max(0, Math.min(1, fallback))
  return Math.max(0, Math.min(1, numeric))
}

export interface DownloadClickIntent {
  href: string
  pageUrl: string
  altBypass: boolean
  ctrlForce: boolean
  at: number
  generic?: boolean
  tabId?: number
  frameId?: number
  opensNewTab?: boolean
  controlHint?: boolean
  downloadAttribute?: boolean
  filename?: string
}

const MEDIA_EXT = /\.(m3u8|mpd|mp4|webm|mkv|mov|avi|m4a|mp3|flac|wav|zip|7z|rar|exe|msi|pdf)(?:$|[?#])/i
// Ordinary downloads the desktop already owns. MEDIA_EXT stays narrower so
// page sniffing does not promote every .docx/.apk request into the media HUD.
const DOWNLOAD_FILE_EXT = /\.(?:m3u8?|mpd|mp4|m4v|webm|mkv|mov|avi|flv|f4v|3gp|m4a|mp3|flac|wav|ogg|opus|aac|metalink|meta4|zip|7z|rar|tar|tgz|gz|bz2|xz|zst|iso|img|exe|msi|msix|appx|apk|appimage|dmg|pkg|deb|rpm|pdf|epub|docx?|xlsx?|pptx?|csv|vsix|nupkg|whl|safetensors|gguf|onnx|cab|bin|jar)(?:$|[?#])/i
// Keep this narrower than MEDIA_EXT: archive and installer downloads can
// legitimately use terse `s`/`e` application parameters, while these paths
// are actual media or adaptive manifests whose signatures are known to rotate.
const DIRECT_PLAYBACK_EXT = /\.(?:m3u8?|mpd|mp4|webm|mkv|mov|avi|m4a|mp3|flac|wav)(?:$|[?#])/i
const SEGMENT_EXT = /\.(?:ts|m4s|cmfv|cmfa|aac)(?:$|[?#])/i
const IMAGE_EXT = /\.(?:avif|bmp|gif|ico|jpe?g|png|svg|webp)(?:$|[?#])/i
const PASSIVE_WEB_EXT = /\.(?:cjs|css|eot|js|json|map|mjs|otf|ttf|wasm|woff2?|xml)(?:$|[?#])/i
const PASSIVE_WEB_MIME = /^(?:application\/(?:ecmascript|javascript|json|ld\+json|manifest\+json|wasm|xml)|font\/|text\/(?:css|javascript|xml))\b/i
const DYNAMIC_DOCUMENT_EXT = /\.(?:asp|aspx|cfm|cgi|do|action|jsp|php\d?)(?:$|[?#])/i
const MANIFEST_EXT = /\.(?:m3u8?|mpd)$/i
const SEGMENT_PATH = /(?:^|[\/_-])(?:init|segment|seg|fragment|frag|chunk|part)[-_]?(?:\d{1,8}|video|audio)?(?:\.|[\/_-]|$)/i
const SEGMENT_MIME = /^(?:video\/mp2t|audio\/(?:aac|mp4a-latm))\b/i
const VOLATILE_QUERY = /^(?:signature|sig|expires?|expiry|policy|key-pair-id|hdnea|hmac|access[_-]?key|x-amz-.+)$/i
const MEDIA_AUTH_QUERY = /^(?:token|auth|authorization|jwt|session|sessionid)$/i
const LL_HLS_RELOAD_QUERY = new Set(['_hls_msn', '_hls_part', '_hls_skip'])
const AD_SIGNAL = /(?:^|[\/_-])(?:ad|ads|advert|advertisement|preroll|midroll|postroll|promo)(?:[\/_-]|$)/i
export const RESOURCE_CACHE_RETENTION_MS = 30 * 60_000
const AD_QUERY_KEYS = new Set(['ad', 'ads', 'advert', 'advertisement', 'preroll', 'midroll', 'postroll', 'promo'])
const AD_QUERY_VALUE_KEYS = new Set(['type', 'kind', 'media', 'role', 'content', 'contenttype'])
const NON_VIDEO_MANIFEST_SIGNAL = /(?:^|[\/_.-])(?:audio(?:only|track)?|subtitle(?:s)?|caption(?:s)?|thumbnail(?:s)?|thumb(?:s)?|sprite(?:s)?|storyboard(?:s)?|preview(?:s)?|iframe|trickplay|ad(?:s)?|advert(?:s|ising)?|preroll|midroll|postroll)(?:[\/_.-]|$)/i
const NON_VIDEO_MANIFEST_QUERY = new Set(['audio', 'subtitle', 'subtitles', 'caption', 'captions', 'ad', 'ads', 'advertisement', 'iframe'])
const GENERIC_MEDIA_NAME = /^(?:(?:video|videoplayback|playback|stream|master|index|playlist|manifest|chunklist|media|output|download|file|vod|live)(?:[-_ ]*(?:\d{3,4}p(?:\d{2,3})?|low|medium|high|sd|hd|fhd|uhd|4k))?|(?:hls[-_ ]*)?(?:\d{3,4}p[-_ ]*)?(?:hls[-_ ]*)?(?:video[-_ ]*stream|视频流)?|(?:hls[-_ ]*)?\d{3,4}p(?:\d{2,3})?)$/i
const OPAQUE_MEDIA_NAME = /^(?:[a-f0-9]{16,}|[a-z0-9_-]{28,})$/i
const NUMERIC_SEGMENT_STEM = /^(?:seg[-_ ]?|chunk[-_ ]?|part[-_ ]?|frag[-_ ]?|bv[a-z0-9]{4,20})?\d+(?:[-_]\d+)*$/i
const PLAYABLE_MEDIA_EXT = /\.(?:m3u8?|mpd|mp4|m4v|webm|mkv|mov|avi|flv|f4v|3gp|ts|m2ts|m4a|mp3|flac|wav|ogg|oga|opus|aac)(?:$|[?#])/i
const KNOWN_MEDIA_FILE_EXT = /\.(mp4|m4v|m4s|cmfv|webm|mkv|mov|avi|flv|f4v|3gp|ts|m2ts|m4a|mp3|flac|wav|ogg|oga|opus|aac)$/i
const PLAYBACK_DISCOVERY_GRACE_MS = 650

function cleanName(value = '', pathValue = false): string {
  let result = value.trim()
  try { result = decodeURIComponent(result) } catch {}
  if (pathValue) result = result.replace(/\\/g, '/').split('/').pop() || ''
  result = result.split(/[?#]/, 1)[0].replace(MANIFEST_EXT, '').replace(/[<>:"/\\|?*]/g, '_').replace(/\s+/g, ' ').trim().replace(/^[. ]+|[. ]+$/g, '')
  result = result.replace(/[\x00-\x1f\x7f]/g, '_')
  if (/^(?:con|prn|aux|nul|conin\$|conout\$|(?:com|lpt)[1-9¹²³]) *(?:\.|$)/i.test(result)) result = '_' + result
  return result.slice(0, 200).replace(/[\uD800-\uDBFF]$/, '').replace(/[. ]+$/, '')
}

/** Server MIME types that already name a file, not a page or octet-stream guess. */
const CONCRETE_DOWNLOAD_MIME = /^(?:application\/(?:(?:x-)?(?:7z-compressed|apple-diskimage|bitbzip2|debian-package|gzip|iso9660-image|msdownload|msi|rar(?:-compressed)?|tar|zip(?:-compressed)?)|epub\+zip|force-download|gzip|java-archive|metalink4?\+xml|pdf|vnd\.(?:android\.package-archive|debian\.binary-package|microsoft\.portable-executable|ms-(?:excel|powerpoint|word)|openxmlformats-officedocument\.[a-z0-9.+-]+)|x-download|x-metalink|zip))\b/i

export function isConcreteDownloadMime(value = ''): boolean {
  return CONCRETE_DOWNLOAD_MIME.test(String(value || '').split(';', 1)[0].trim())
}

/** True when a URL path or filename already names an ordinary download file. */
export function looksLikeDownloadFile(value = ''): boolean {
  const candidate = String(value || '').trim()
  if (!candidate) return false
  try {
    if (/^[a-z][a-z0-9+.-]*:/i.test(candidate)) {
      const url = new URL(candidate)
      if (!['http:', 'https:'].includes(url.protocol)) return false
      return DOWNLOAD_FILE_EXT.test(url.pathname)
    }
  } catch {
    return false
  }
  return DOWNLOAD_FILE_EXT.test(candidate.split(/[\\/]/).pop() || candidate)
}

export function isPlayableMediaResource(
  resource: Pick<MediaResource, 'kind' | 'url' | 'mimeType' | 'filename' | 'audioUrl'>,
): boolean {
  if (Boolean(resource.audioUrl?.trim())) return false
  if (resource.kind === 'hls' || resource.kind === 'dash' || resource.kind === 'media') return true
  const mime = String(resource.mimeType || '').split(';', 1)[0].trim().toLowerCase()
  if (mime.startsWith('video/') || mime.startsWith('audio/') || mime.includes('mpegurl') || mime.includes('dash+xml')) {
    return true
  }
  const filename = String(resource.filename || '').trim()
  if (filename && PLAYABLE_MEDIA_EXT.test(filename)) return true
  try {
    const pathname = decodeURIComponent(new URL(resource.url).pathname)
    return PLAYABLE_MEDIA_EXT.test(pathname)
  } catch {
    return PLAYABLE_MEDIA_EXT.test(resource.url)
  }
}

export function isGenericMediaName(value = ''): boolean {
  const name = cleanName(value, true)
  if (!name) return true
  const stem = name.includes('.') ? name.slice(0, name.lastIndexOf('.')) : name
  const compact = stem.replace(/\s+/g, '')
  return GENERIC_MEDIA_NAME.test(stem)
    || OPAQUE_MEDIA_NAME.test(compact)
    // 短 CDN 媒体 ID 常有多组穿插的数字。保留带年份、集数或分隔符的普通文件名。
    || (KNOWN_MEDIA_FILE_EXT.test(name) && /^[a-z0-9]{12,27}$/i.test(stem) && /\d[a-z]+\d[a-z]+\d/i.test(stem))
    || NUMERIC_SEGMENT_STEM.test(compact)
}

function urlNames(value = ''): string[] {
  try {
    const url = new URL(value)
    const candidates = ['filename', 'file', 'title', 'name', 'download']
      .map(key => cleanName(url.searchParams.get(key) || '', true))
      .filter(Boolean)
    const leaf = cleanName(url.pathname, true)
    return leaf ? [...candidates, leaf] : candidates
  } catch {
    return []
  }
}

function cleanMediaExtension(
  resource: Pick<MediaResource, 'kind' | 'url' | 'filename' | 'mimeType' | 'audioUrl'>,
): string {
  if (resource.audioUrl) return '.mp4'
  const extractExt = (raw = ''): string => {
    const match = raw.split(/[?#]/, 1)[0].match(KNOWN_MEDIA_FILE_EXT)
    if (!match) return ''
    const ext = match[1].toLowerCase()
    if (ext === 'm4s' || ext === 'cmfv' || ext === 'm4v') return '.mp4'
    return `.${ext}`
  }
  const fromFilename = extractExt(resource.filename || '')
  if (fromFilename) return fromFilename
  try {
    const fromUrl = extractExt(decodeURIComponent(new URL(resource.url).pathname))
    if (fromUrl) return fromUrl
  } catch {
    const fromRawUrl = extractExt(resource.url)
    if (fromRawUrl) return fromRawUrl
  }
  const mime = String(resource.mimeType || '').split(';', 1)[0].trim().toLowerCase()
  if (mime === 'video/webm') return '.webm'
  if (mime === 'video/x-matroska') return '.mkv'
  if (mime === 'video/quicktime') return '.mov'
  if (mime.startsWith('video/')) return '.mp4'
  if (mime === 'audio/mpeg' || mime === 'audio/mp3') return '.mp3'
  if (mime === 'audio/mp4' || mime === 'audio/x-m4a') return '.m4a'
  if (mime === 'audio/flac') return '.flac'
  if (mime === 'audio/wav' || mime === 'audio/x-wav') return '.wav'
  if (mime === 'audio/opus') return '.opus'
  if (mime === 'audio/ogg') return '.ogg'
  if (mime === 'audio/aac') return '.aac'
  return resource.kind === 'media' ? '.mp4' : ''
}

function buildStemWithExtension(stemRaw: string, ext: string): string {
  const stripped = stemRaw.replace(KNOWN_MEDIA_FILE_EXT, '').replace(/[.\s]+$/, '')
  if (!ext) return cleanName(stripped)
  const budget = Math.max(1, 200 - ext.length)
  let truncated = stripped.slice(0, budget).replace(/[\uD800-\uDBFF]$/, '').replace(/[. ]+$/, '')
  if (!truncated) truncated = 'video'
  return `${truncated}${ext}`
}

export function suggestedResourceFilename(
  resource: Pick<MediaResource, 'kind' | 'url' | 'pageUrl' | 'title' | 'filename' | 'mimeType' | 'audioUrl'>,
): string {
  const hasSplitAudio = Boolean(resource.audioUrl && resource.audioUrl.trim())
  if ((resource.kind === 'hls' || resource.kind === 'dash') && !hasSplitAudio) {
    const candidates = [
      cleanName(resource.filename || '', true),
      cleanName(resource.title || ''),
      ...urlNames(resource.pageUrl),
      ...urlNames(resource.url),
    ].filter(Boolean)
    return candidates.find(value => !isGenericMediaName(value)) || candidates[0] || 'download'
  }

  let urlBasename = ''
  try { urlBasename = cleanName(new URL(resource.url).pathname, true) } catch {}
  const explicitFilename = cleanName(resource.filename || '', true)
  const sanitizedTitle = cleanName(resource.title || '')
  const genericLeaf = isGenericMediaName(explicitFilename || urlBasename)

  if (hasSplitAudio || resource.kind === 'media' || (genericLeaf && Boolean(sanitizedTitle))) {
    const ext = cleanMediaExtension(resource)
    if (sanitizedTitle && !isGenericMediaName(sanitizedTitle)) {
      return buildStemWithExtension(sanitizedTitle, ext)
    }
    if (explicitFilename && !isGenericMediaName(explicitFilename)) {
      if (hasSplitAudio || /\.m4s$/i.test(explicitFilename)) {
        return buildStemWithExtension(explicitFilename, '.mp4')
      }
      return explicitFilename
    }
    const pageFallback = urlNames(resource.pageUrl).find(value => !isGenericMediaName(value))
    if (pageFallback) {
      return buildStemWithExtension(pageFallback, ext)
    }
    if (explicitFilename) {
      return hasSplitAudio || /\.m4s$/i.test(explicitFilename)
        ? buildStemWithExtension(explicitFilename, '.mp4')
        : explicitFilename
    }
    if (sanitizedTitle) {
      return buildStemWithExtension(sanitizedTitle, ext)
    }
    if (urlBasename) {
      return hasSplitAudio || /\.m4s$/i.test(urlBasename)
        ? buildStemWithExtension(urlBasename, '.mp4')
        : urlBasename
    }
    return ext ? `download${ext}` : 'download'
  }

  return cleanName(resource.filename || resource.title || '', true)
}

export function isPlayableMediaName(name: string): boolean {
  return PLAYABLE_MEDIA_EXT.test(name)
}

export function classifyResource(url: string, mimeType = ''): ResourceKind | null {
  if (!url.startsWith('http://') && !url.startsWith('https://')) return null
  if (SEGMENT_EXT.test(url)) return null
  const mime = mimeType.toLowerCase()
  // Login/error pages can keep the requested .m3u8/.mpd URL. Their explicit
  // MIME outweighs the suffix; generic XML remains valid for DASH manifests.
  if (mime.startsWith('text/html') || mime.startsWith('application/xhtml+xml') || mime.startsWith('image/')
    || PASSIVE_WEB_MIME.test(mime) && !/^(?:application|text)\/xml\b/.test(mime)) return null
  if (/\.m3u8?(?:$|[?#])/i.test(url) || mime.includes('mpegurl')) return 'hls'
  if (/\.mpd(?:$|[?#])/i.test(url) || mime.includes('dash+xml')) return 'dash'
  if (mime.startsWith('video/') || mime.startsWith('audio/')) return 'media'
  // Query `mime=video/mp4` is a CDN hint, not a JSON/HTML/JS body. Playurl APIs
  // must stay out of the overlay even when they copy player query names.
  if (PASSIVE_WEB_MIME.test(mime)) return null
  if (isCommonMediaStreamUrl(url)) return 'media'
  if (/\.(?:metalink|meta4)(?:$|[?#])/i.test(url) || mime.includes('metalink')) return 'file'
  return MEDIA_EXT.test(url) || mime.includes('octet-stream') ? 'file' : null
}

/**
 * Classify a URL taken from a media element that has actually started playing.
 *
 * Unlike a passive network response, `HTMLMediaElement.currentSrc` is direct
 * playback evidence. It can therefore safely promote extension-less endpoints
 * and ordinary MP4 file URLs to `media` while still preserving HLS/DASH kinds.
 * This also avoids waiting for PerformanceObserver/webRequest, which Firefox
 * does not consistently deliver for media created inside an iframe.
 */
export function classifyPlaybackSource(url: string, mimeType = ''): ResourceKind | null {
  if (!/^https?:\/\//i.test(url)) return null
  const kind = classifyResource(url, mimeType)
  if (kind === 'hls' || kind === 'dash') return kind
  if (kind === 'media') return kind
  // An empty `video[src]` is resolved by DOM URL getters to the document URL
  // on several sites.  Never convert a page controller such as
  // `view_video.php` into a media task merely because it was observed near a
  // player.  A genuine PHP media endpoint is still retained when its network
  // response supplies a video/audio MIME type above.
  if (DYNAMIC_DOCUMENT_EXT.test(url)) return null
  // currentSrc can still point at a poster, script, or stylesheet when the
  // player has not bound a real stream yet.
  if (IMAGE_EXT.test(url) || PASSIVE_WEB_EXT.test(url)) return null
  return 'media'
}

/** Remove LL-HLS blocking-reload cursors that expire after each playlist poll. */
export function canonicalMediaUrl(url: string, kind?: ResourceKind | null): string {
  const resourceKind = kind || classifyResource(url)
  if (resourceKind !== 'hls') return url
  return removeRawQueryParameters(url, LL_HLS_RELOAD_QUERY)
}

export interface PlaybackContext {
  sourceUrls: string[]
  startedAt: number
  mseResourceUrls?: string[]
}

function stringArray(values: unknown): string[] {
  return Array.isArray(values) ? values.filter((item): item is string => typeof item === 'string') : []
}

/** Match SegmentTemplate wildcards without backtracking over a manifest-supplied pattern. */
function matchesPlaybackPath(pattern: string, path: string): boolean {
  const [prefix, ...parts] = pattern.split('*')
  if (!parts.length) return path === prefix
  const suffix = parts.pop()!
  if (!path.startsWith(prefix) || !path.endsWith(suffix)) return false
  let offset = prefix.length
  for (const part of parts) {
    const index = path.indexOf(part, offset)
    if (index < 0) return false
    offset = index + part.length
  }
  return offset <= path.length - suffix.length
}

function mseEvidenceAffinity(resource: MediaResource, mediaUrl: string): number {
  if (stringArray(resource.playbackUrlHashes).includes(resourceId(resourceFingerprint({ kind: resource.kind, url: mediaUrl })))) return 1_000
  const candidates = [resource.url, ...(resource.playbackUrls || [])]
  const exact = Math.max(...candidates.map(candidate => {
    try {
      // Use the same stable-query rules as resource deduplication: rotating
      // signatures may differ, but semantic parameters such as camera/channel
      // ids must still distinguish two resources on one CDN endpoint.
      if (resourceFingerprint({ kind: resource.kind, url: candidate })
        === resourceFingerprint({ kind: resource.kind, url: mediaUrl })) return 1_000
    } catch {}
    return -1
  }))
  const pattern = Math.max(-1, ...(resource.playbackPatterns || []).map(candidate => {
    try {
      const expected = stableResourceUrl({ kind: resource.kind, url: candidate })
      const actual = stableResourceUrl({ kind: resource.kind, url: mediaUrl })
      if (expected.origin !== actual.origin || expected.search !== actual.search) return -1
      // Path specificity must never outrank an exact response URL/hash.
      return matchesPlaybackPath(expected.pathname, actual.pathname)
        ? 900 + Math.min(99, expected.pathname.replace(/\*/g, '').length)
        : -1
    } catch {
      return -1
    }
  }))
  return Math.max(exact, pattern)
}

function mseCorrelatedResources(
  resources: MediaResource[],
  playback: PlaybackContext,
): MediaResource[] {
  const evidence = playback.mseResourceUrls || []
  if (!evidence.length) return []
  const ranked = compactResources(resources, resources.length)
    .filter(item => {
      // 实际追加的分片已证明归属；提前加载后长时间暂停不能使清单失配。
      if (['hls', 'dash', 'media'].includes(item.kind)) return true
      // PerformanceObserver classifies progressive MP4/WebM as `file`. Bind
      // that file only when SourceBuffer bytes are the same object, never by
      // sharing a CDN folder with fragments.
      return item.kind === 'file' && DIRECT_PLAYBACK_EXT.test(item.url)
    })
    .map(item => {
      const scores = evidence.map(url => mseEvidenceAffinity(item, url))
      return { item, affinity: Math.max(...scores), matches: scores.filter(score => score >= 900).length }
    })
    // 同目录和请求时间不能证明播放器归属；只采用实际追加的响应 URL 或清单片段模式。
    .filter(entry => entry.affinity >= 900)
  if (!ranked.length) return []
  const mostMatches = Math.max(...ranked.map(entry => entry.matches))
  const strongest = ranked.filter(entry => entry.matches === mostMatches)
  const best = Math.max(...strongest.map(entry => entry.affinity))
  const sorted = strongest
    .filter(entry => entry.affinity === best)
    .sort((left, right) => resourceRank(right.item) - resourceRank(left.item)
      || (right.item.height || 0) - (left.item.height || 0)
      || (right.item.bandwidth || 0) - (left.item.bandwidth || 0)
      || right.item.seenAt - left.item.seenAt)
  // The same progressive response is commonly observed twice: the network
  // observer initially classifies it as `file`, then SourceBuffer ownership
  // upgrades it to `media`. Within an exact MSE correlation these are one
  // playable resource, so collapse only identical stable URLs while retaining
  // semantic query parameters that distinguish streams.
  const unique = new Map<string, MediaResource>()
  for (const entry of sorted) {
    let key = entry.item.url
    try { key = stableResourceUrl({ url: entry.item.url, kind: 'media' }).href } catch {}
    if (!unique.has(key)) unique.set(key, entry.item)
  }
  return [...unique.values()]
}

const STREAM_FAMILY_QUALITY_QUERY = /^(?:q|quality|res|resolution|height|width|bitrate|bandwidth|br|itag|profile|level|rendition|variant|fmt|format|codec|codecs|abr|vbr)$/i
const STREAM_FAMILY_QUALITY_SEGMENT = /^(?:\d{3,4}p(?:\d{2,3})?|\d{3,4}x\d{3,4}|\d+(?:\.\d+)?[km]bps?|\d+k|4k|8k|2k|uhd|fhd|hd|sd|ld|high|medium|med|low|auto|source|origin|orig|avc|hevc|h264|h265|vp9|av1|hls|dash|llhls|cmaf|fmp4|ts)$/i
const STREAM_FAMILY_GENERIC_LEAF = /^(?:master|index|playlist|manifest|chunklist|stream|video|media|prog_index|live|vod|event|llhls)$/i
const STREAM_FAMILY_SUFFIX_QUALITY = /(?:[-_.](?:\d{3,4}p(?:\d{2,3})?|\d{3,4}x\d{3,4}|\d+(?:\.\d+)?[km]bps?|\d+k|4k|8k|2k|uhd|fhd|hd|sd|ld|high|medium|med|low|llhls|h264|h265|avc|hevc|vp9|av1))+$/i
const PLAYER_BOUND_OWNER = /^(?:media-element|mse-source-buffer):.+$/

function stableHref(resource: Pick<MediaResource, 'url' | 'kind'>): string {
  try {
    return stableResourceUrl(resource).href
  } catch {
    return resource.url.split('#', 1)[0]
  }
}

/**
 * Derive a conservative stream-family key for MSE multi-manifest disambiguation.
 *
 * Strips only manifest extensions and quality/rendition labels while keeping
 * semantic stream identifiers (path stems and non-quality query parameters)
 * intact, so unrelated videos such as `one.mpd` and `two.mpd` never collapse.
 */
function streamFamilyKey(resource: Pick<MediaResource, 'url' | 'kind'>): string {
  try {
    const url = stableResourceUrl(resource)
    const params = new URLSearchParams(url.search)
    for (const key of [...params.keys()]) {
      if (STREAM_FAMILY_QUALITY_QUERY.test(key)) params.delete(key)
    }
    params.sort()
    const rawSegments = decodeURIComponent(url.pathname)
      .split('/')
      .filter(Boolean)
    if (!rawSegments.length) return ''
    const lastIndex = rawSegments.length - 1
    rawSegments[lastIndex] = rawSegments[lastIndex].replace(/\.(?:m3u8?|mpd|mp4|m4v|webm|mkv|mov|avi|m4a|mp3)$/i, '')
    const segments = rawSegments.filter(Boolean)
    while (segments.length > 1 && (STREAM_FAMILY_GENERIC_LEAF.test(segments[segments.length - 1]) || STREAM_FAMILY_QUALITY_SEGMENT.test(segments[segments.length - 1]))) {
      segments.pop()
    }
    if (!segments.length) return ''
    const strippedLeaf = segments[segments.length - 1].replace(STREAM_FAMILY_SUFFIX_QUALITY, '')
    if (strippedLeaf) segments[segments.length - 1] = strippedLeaf
    else if (segments.length > 1) segments.pop()
    else if (STREAM_FAMILY_QUALITY_SEGMENT.test(segments[0])) return ''
    const stem = segments.join('/').toLowerCase()
    const query = params.toString()
    if (!stem && !query) return ''
    return `${url.origin}/${stem}${query ? `?${query}` : ''}`
  } catch {
    return ''
  }
}

/**
 * Fold MSE-correlated child playlists into their owning master manifest when
 * both appear in the correlated set (e.g. nested playlists or DASH/cross-kind
 * children not already collapsed by `compactResources`).
 */
function foldCorrelatedMasterFamily(correlated: MediaResource[]): MediaResource[] {
  if (correlated.length <= 1) return correlated
  const hrefs = correlated.map(item => stableHref(item))
  const owned = new Set<number>()
  for (let i = 0; i < correlated.length; i += 1) {
    const child = correlated[i]
    const childHref = hrefs[i]
    const childManifestSameKind = child.manifestUrl ? stableHref({ url: child.manifestUrl, kind: child.kind }) : ''
    for (let j = 0; j < correlated.length; j += 1) {
      if (i === j) continue
      const parent = correlated[j]
      const parentHref = hrefs[j]
      const listedInParent = (parent.variants || []).some(variant => stableHref({ url: variant.url, kind: child.kind }) === childHref)
        || (parent.renditionUrls || []).some(url => stableHref({ url, kind: child.kind }) === childHref)
        || (Boolean(parent.evidence?.includes('site_player_metadata'))
          && (parent.playbackUrls || []).some(url => stableHref({ url, kind: child.kind }) === childHref))
      const pointsToParent = Boolean(childManifestSameKind && childManifestSameKind === parentHref)
        || Boolean(child.manifestUrl && stableHref({ url: child.manifestUrl, kind: parent.kind }) === parentHref)
      if (listedInParent || pointsToParent) {
        owned.add(i)
        break
      }
    }
  }
  const roots = correlated.filter((_, index) => !owned.has(index))
  return roots.length ? roots : correlated
}

function shareSameStreamFamily(items: MediaResource[]): boolean {
  if (items.length <= 1) return true
  const manifestKeys = items.map(item => (item.manifestUrl ? stableHref({ url: item.manifestUrl, kind: item.kind }) : ''))
  if (manifestKeys[0] && manifestKeys.every(key => key === manifestKeys[0])) return true
  const owners = items.map(item => item.owner || '')
  if (PLAYER_BOUND_OWNER.test(owners[0]) && owners.every(owner => owner === owners[0])) return true
  const familyKeys = items.map(item => streamFamilyKey(item))
  return Boolean(familyKeys[0]) && familyKeys.every(key => key === familyKeys[0])
}

function isNonVideoManifest(resource: Pick<MediaResource, 'url'>): boolean {
  let pathnameAndQuery = resource.url
  try {
    const url = new URL(resource.url)
    pathnameAndQuery = `${decodeURIComponent(url.pathname)}?${decodeURIComponent(url.search)}`
    for (const [key, value] of url.searchParams) {
      if (['type', 'track', 'kind', 'media'].includes(key.toLowerCase()) && NON_VIDEO_MANIFEST_QUERY.has(value.toLowerCase())) return true
    }
  } catch {}
  return NON_VIDEO_MANIFEST_SIGNAL.test(pathnameAndQuery)
}

function hasAdvertSignal(value: string): boolean {
  try {
    const url = new URL(value)
    if (AD_SIGNAL.test(decodeURIComponent(url.pathname))) return true
    for (const [rawKey, rawValue] of url.searchParams) {
      const key = rawKey.toLowerCase()
      const parameter = rawValue.trim().toLowerCase()
      if (AD_QUERY_KEYS.has(key) && !['', '0', 'false', 'no', 'off'].includes(parameter)) return true
      if (AD_QUERY_VALUE_KEYS.has(key) && /^(?:ad|ads|advert|advertisement|preroll|midroll|postroll|promo)(?:[-_].*)?$/.test(parameter)) return true
    }
    return false
  } catch {
    return AD_SIGNAL.test(value)
  }
}

export function stripCookieHeaders(headers?: Record<string, string>): Record<string, string> | undefined {
  if (!headers) return undefined
  const out: Record<string, string> = {}
  for (const [rawKey, rawValue] of Object.entries(headers)) {
    const key = rawKey.trim().toLowerCase()
    if (!key || key === 'cookie' || key === 'proxy-authorization') continue
    if (rawValue !== undefined && rawValue !== null) out[rawKey] = String(rawValue)
  }
  return Object.keys(out).length ? out : undefined
}

export function stripHeadersForRenderer<T extends { requestHeaders?: Record<string, string>; variants?: MediaVariant[] }>(
  resource: T,
): Omit<T, 'requestHeaders'> {
  const { requestHeaders: _omitted, ...rest } = resource
  return rest
}

export function selectMediaVariant(resource: MediaResource, variant: MediaVariant): MediaResource {
  const resolvedAudioUrl = variant.audioUrl || resource.audioUrl
  let sameOrigin = false
  try {
    sameOrigin = new URL(variant.url).origin === new URL(resource.url).origin
  } catch {
    sameOrigin = false
  }
  const { requestHeaders: _parentHeaders, ...baseResource } = resource
  return {
    ...baseResource,
    ...(sameOrigin && resource.requestHeaders ? { requestHeaders: resource.requestHeaders } : {}),
    ...variant,
    ...(resolvedAudioUrl ? { audioUrl: resolvedAudioUrl } : {}),
    variants: undefined,
    manifestUrl: resource.kind === 'hls' || resource.kind === 'dash' ? resource.url : undefined,
    preferredBandwidth: variant.bandwidth || 0,
    preferredHeight: variant.height || 0,
    preferredVariantId: variant.variantId || (resource.kind === 'hls' ? variant.url : undefined),
  }
}

/** 确认状态保留用户所选线路和清晰度，不受发给 Core 的主清单改写影响。 */
export function downloadSelectionKey(resource: MediaResource): string {
  return resourceId(resourceFingerprint(resource))
}

export function resourceFingerprint(resource: Pick<MediaResource, 'url' | 'kind'> & Partial<Pick<MediaResource, 'preferredBandwidth' | 'preferredHeight'>>): string {
  const selection = resource.preferredBandwidth || resource.preferredHeight
    ? `:quality:${resource.preferredBandwidth || 0}:${resource.preferredHeight || 0}` : ''
  try {
    const url = stableResourceUrl(resource)
    return `${resource.kind}:${url.href}${selection}`
  } catch {
    return `${resource.kind}:${resource.url.split('#', 1)[0]}${selection}`
  }
}

function stableResourceUrl(resource: Pick<MediaResource, 'url' | 'kind'>): URL {
  const url = new URL(canonicalMediaUrl(resource.url, resource.kind))
  url.hash = ''
  // A few CDN families use terse signature keys (s/e/_t) rather than the
  // conventional token/expires names. Treat the trio as volatile only when s
  // and e occur together, so an ordinary semantic `e` stays meaningful.
  const hasShortLivedSignature = usesShortLivedMediaSignature(resource)
  const adaptiveOrMedia = ['hls', 'dash', 'media'].includes(resource.kind)
  const parameters = new URLSearchParams(url.search)
  const names: string[] = []
  parameters.forEach((_value, key) => names.push(key))
  for (const key of names) {
    if (
      VOLATILE_QUERY.test(key)
      || (adaptiveOrMedia && MEDIA_AUTH_QUERY.test(key))
      || (hasShortLivedSignature && ['s', 'e', '_t'].includes(key.toLowerCase()))
    ) {
      parameters.delete(key)
    }
  }
  parameters.sort()
  url.search = parameters.toString()
  return url
}

/**
 * Some video CDNs use terse `s`/`e`/`_t` values instead of conventional
 * token/expiry names.  Direct MP4 observations are initially classified as a
 * generic file by PerformanceObserver, so this deliberately includes known
 * direct playback paths even when their current kind is `file`.
 */
export function usesShortLivedMediaSignature(resource: Pick<MediaResource, 'url' | 'kind'>): boolean {
  try {
    const url = new URL(resource.url)
    const names = new Set<string>()
    url.searchParams.forEach((_value, key) => names.add(key.toLowerCase()))
    return names.has('s')
      && names.has('e')
      && (['hls', 'dash', 'media'].includes(resource.kind) || DIRECT_PLAYBACK_EXT.test(url.pathname))
  } catch {
    return false
  }
}

/**
 * Return false only for a recognised short-lived media signature which has
 * already expired (or has too little lifetime left for the desktop probe).
 * Unknown `e` formats are left to the browser's successful response evidence
 * instead of guessing their server-specific meaning.
 */
export function isShortLivedMediaSignatureUsable(
  resource: Pick<MediaResource, 'url' | 'kind'>,
  now = Date.now(),
  minimumRemainingMs = 45_000,
): boolean {
  if (!usesShortLivedMediaSignature(resource)) return true
  try {
    const raw = Array.from(new URL(resource.url).searchParams).find(([key]) => key.toLowerCase() === 'e')?.[1] || ''
    if (!/^\d{10}(?:\d{3})?$/.test(raw)) return true
    const expiresAt = raw.length === 10 ? Number(raw) * 1_000 : Number(raw)
    return Number.isFinite(expiresAt) && expiresAt > now + minimumRemainingMs
  } catch {
    return true
  }
}

/**
 * Browser media elements and network observers can see the same stream with
 * different short-lived signatures (or a differently ordered query string).
 * Compare their stable fingerprint instead of demanding byte-for-byte URL
 * equality, but keep meaningful parameters such as quality in the key so two
 * separate renditions never become one-click equivalents.
 */
/**
 * Empty or page-local `video[src]` resolves to the document URL. That HTML
 * watch page is not a downloadable stream, even when the attribute is present.
 * A direct media URL opened in the tab (`movie.mp4`) still classifies.
 */
export function isSameDocumentPlaybackFallback(sourceUrl: string, pageUrl: string): boolean {
  if (!sourceUrl || !pageUrl) return false
  try {
    const source = new URL(sourceUrl)
    const page = new URL(pageUrl)
    if (!['http:', 'https:'].includes(source.protocol) || !['http:', 'https:'].includes(page.protocol)) return false
    source.hash = ''
    page.hash = ''
    if (source.href !== page.href) return false
  } catch {
    return false
  }
  return classifyResource(sourceUrl) == null
}

export function resourceMatchesPlaybackSource(resource: Pick<MediaResource, 'url' | 'kind' | 'variants'>, sourceUrl: string): boolean {
  if (!sourceUrl || sourceUrl.startsWith('blob:')) return false
  if (sourceUrl === resource.url) return true
  try {
    const source = new URL(sourceUrl)
    if (!['http:', 'https:'].includes(source.protocol)) return false
  } catch {
    return false
  }
  const fingerprint = resourceFingerprint({ kind: resource.kind, url: sourceUrl })
  // Compaction folds HLS child playlists into the master; currentSrc may still
  // expose that exact video variant. Audio/subtitle renditions are not video sources.
  return [resource.url, ...(resource.kind === 'hls' ? (resource.variants || []).map(variant => variant.url) : [])]
    .some(url => resourceFingerprint({ kind: resource.kind, url }) === fingerprint)
}

export const TINY_AUDIO_BYTES = 16 * 1024

export function isUsefulResource(resource: MediaResource): boolean {
  if (!resource.url || !resource.kind) return false
  if (resource.statusCode && (resource.statusCode < 200 || resource.statusCode >= 400)) return false
  if (resource.method && !['GET', 'POST'].includes(resource.method.toUpperCase())) return false
  if ((resource.kind === 'hls' || resource.kind === 'dash') && isNonVideoManifest(resource)) return false
  if (resource.kind === 'hls' || resource.kind === 'dash') return true
  let path = resource.url
  try { path = decodeURIComponent(new URL(resource.url).pathname) } catch {}
  const confirmedFullTrack = Boolean(
    resource.evidence?.includes('site_player_metadata')
    || resource.evidence?.includes('mse_full_track'),
  )
  if (!confirmedFullTrack && (SEGMENT_EXT.test(resource.url) || SEGMENT_MIME.test(resource.mimeType || '') || isMseMediaSliceUrl(resource.url))) return false
  if (SEGMENT_PATH.test(path) && (!resource.size || resource.size < 8 * 1024 * 1024)) return false
  if (hasAdvertSignal(resource.url) && (!resource.duration || resource.duration < 60) && (!resource.size || resource.size < 20 * 1024 * 1024)) return false
  if (isTinyUnplayedAudio(resource)) return false
  return true
}

function playedByElement(resource: MediaResource): boolean {
  return Boolean(resource.evidence?.includes('playback_confirmed'))
}

// 跨域资源计时没有 MIME，可能把同一音频记为 file。仅在匹配提示音时统一类型。
function tinyAudioKey(resource: MediaResource, separateFrames: boolean): string {
  const fingerprint = resourceFingerprint(resource.kind === 'file' ? { ...resource, kind: 'media' } : resource)
  return separateFrames ? `${fingerprint}:frame:${frameKey(resource)}` : fingerprint
}

// 页面提示音（如 YouTube 搜索音效）只有几 KB，未被 <audio> 播放过就不当作媒体。
function isTinyUnplayedAudio(resource: MediaResource): boolean {
  if (!resource.size || resource.size >= TINY_AUDIO_BYTES || playedByElement(resource)) return false
  if (resource.kind === 'hls' || resource.kind === 'dash') return false
  let path = resource.url
  try { path = decodeURIComponent(new URL(resource.url).pathname) } catch {}
  return /^audio\//i.test(resource.mimeType || '') || /\.(?:mp3|m4a|aac|ogg|oga|opus|wav|flac)$/i.test(path)
}

/**
 * Resources shown in the Popup default view (`showCandidates === false`).
 *
 * Includes playback-confirmed media, high-confidence inspected adaptive
 * manifests (`.m3u8`, `.mpd`), Bilibili dual-track metadata, and direct
 * `<audio>` / `<video>` element streams even when paused or scrolled off-screen.
 */
export function isDefaultPopupResource(resource: MediaResource): boolean {
  const evidence = resource.evidence || []
  if (evidence.includes('playback_confirmed')) return true
  if ((resource.kind === 'hls' || resource.kind === 'dash') && resource.inspected === true) {
    return !isNonVideoManifest(resource)
  }
  if (evidence.includes('site_player_metadata') || evidence.includes('mse_full_track')) return true
  if (resource.kind === 'media' && (
    evidence.includes('current_src')
    || Boolean(resource.mimeType?.toLowerCase().startsWith('audio/'))
    || /\.(?:mp3|flac|wav|m4a|aac|ogg|oga|opus)(?:$|[?#])/i.test(resource.url)
  )) {
    return true
  }
  return false
}

export function resourceRank(resource: MediaResource): number {
  let score = resource.kind === 'hls' ? 500 : resource.kind === 'dash' ? 480 : resource.kind === 'media' ? 300 : 100
  if (resource.variants?.length) score += 80
  if (resource.inspected) score += 15
  if (resource.isLive === true) score += 90
  else if (resource.isLive === false && resource.duration && resource.duration < 30) score -= 80
  if (resource.lowLatencyLive) score += 10
  if (resource.partOnlyLive) score -= 25
  if (resource.duration && resource.duration >= 60) score += 60
  else if (resource.duration && resource.duration >= 10) score += 20
  if (resource.height) score += Math.min(50, Math.round(resource.height / 40))
  if (resource.size && resource.size >= 20 * 1024 * 1024) score += 40
  else if (resource.size && resource.size >= 2 * 1024 * 1024) score += 15
  const likelyBytes = resource.size || resource.estimatedSize || 0
  if (likelyBytes >= 500 * 1024 * 1024) score += 30
  else if (likelyBytes >= 100 * 1024 * 1024) score += 20
  else if (likelyBytes >= 20 * 1024 * 1024) score += 10
  if (resource.title && !isGenericMediaName(resource.title)) score += 20
  return score
}

export function likelyResourceBytes(resource: Pick<MediaResource, 'size' | 'estimatedSize' | 'duration' | 'bandwidth'>): number {
  if (Number(resource.size) > 0) return Number(resource.size)
  if (Number(resource.estimatedSize) > 0) return Number(resource.estimatedSize)
  if (Number(resource.duration) > 0 && Number(resource.bandwidth) > 0) {
    return Math.round(Number(resource.duration) * Number(resource.bandwidth) / 8)
  }
  return 0
}

/**
 * Keep detection quiet until playback starts. Exact media-element sources are
 * strongest evidence. MSE/blob players expose no usable currentSrc, so retain
 * adaptive manifests fetched shortly before playback and throughout the same
 * playback session. Sites often preload a manifest well before the user
 * presses play or request a rendition after the initial buffering period.
 */
export function visiblePlaybackResources(
  resources: MediaResource[],
  playback: PlaybackContext | null,
  limit = 8,
  allowAdaptiveFallback = true,
): MediaResource[] {
  if (!playback) return []
  const sources = playback.sourceUrls.filter(Boolean)
  // Do not require the manifest to arrive in the first few seconds after play:
  // that dropped legitimate preloaded VOD streams and late quality switches.
  // We still require a user-started playback event and only accept adaptive
  // manifests; generic video responses remain too ambiguous for MSE players.
  const adaptiveSessionFloor = playback.startedAt - 3 * 60_000
  const candidates = compactResources(resources, resources.length)
    .filter(item => ['hls', 'dash', 'media'].includes(item.kind))
    .map(item => ({
      item,
      evidence: sources.some(source => resourceMatchesPlaybackSource(item, source)) ? 3
        : allowAdaptiveFallback && item.seenAt >= adaptiveSessionFloor && (item.kind === 'hls' || item.kind === 'dash') ? 2
          : 0,
      bytes: likelyResourceBytes(item),
    }))
    .filter(entry => entry.evidence > 0)
  const exact = candidates.filter(entry => entry.evidence === 3)
  let visible = exact.length ? exact : candidates
  if (!exact.length && visible.length > 1) {
    // Multiple raw manifests around one MSE player are ambiguous until at
    // least one has actually been parsed. A pre-roll often arrives first and
    // otherwise wins by recency/bitrate for a few seconds. Inspection is local
    // and bounded, so waiting here makes the per-video button accurate without
    // delaying the common single-manifest case.
    const inspected = visible.filter(entry => entry.item.inspected === true)
    // Give the first manifest probe a short grace period so an opening ad can
    // still be separated from the real stream. If the CDN rejects inspection,
    // expose the bounded candidates shortly afterwards instead of leaving the
    // overlay in an endless “正在识别” state.
    if (inspected.length) visible = inspected
    else if (Date.now() - playback.startedAt >= PLAYBACK_DISCOVERY_GRACE_MS) visible = visible.slice(0, limit)
    else return []
    // A pre-roll is normally a short, end-listed VOD requested immediately
    // before the real live manifest. Once inspection has confirmed a live
    // playlist from this playback session, do not put those two unrelated
    // streams in the same player menu or let bitrate make the advert win.
    const recentLive = visible.filter(entry => entry.item.isLive === true
      && entry.item.inspected === true
      && entry.item.seenAt >= playback.startedAt - 10_000)
    if (recentLive.length) {
      // Live rendition polling refreshes the active stream continuously. Keep
      // streams in the newest poll cluster; an old preloaded/background live
      // manifest must not remain beside the currently advancing player.
      // Keep every verified live route in the newest observation cluster.
      // Some sites request both a PART-only low-latency route and a regular
      // completed-segment route for the same player. Silently discarding the
      // latter made the less stable route the only one-click choice.
      const livePool = recentLive
      const newestLiveObservation = Math.max(...livePool.map(entry => entry.item.seenAt))
      visible = livePool.filter(entry => newestLiveObservation - entry.item.seenAt <= 15_000)
    } else {
      const knownShortVod = (entry: typeof visible[number]) => entry.item.inspected === true
        && entry.item.isLive === false
        && Number(entry.item.duration) > 0
        && Number(entry.item.duration) < 45
      if (visible.some(entry => !knownShortVod(entry))) {
        visible = visible.filter(entry => !knownShortVod(entry))
      }
    }
  }
  visible.sort((left, right) => right.evidence - left.evidence
    || resourceRank(right.item) - resourceRank(left.item)
    || (right.item.height || 0) - (left.item.height || 0)
    || (right.item.bandwidth || 0) - (left.item.bandwidth || 0)
    || right.bytes - left.bytes
    || right.item.seenAt - left.item.seenAt)
  // IDM-style panel behavior: a real media-element source wins outright. For
  // MSE/blob playback, only adaptive manifests can represent the current
  // video; arbitrary video/* responses are often ads, thumbnails, or short
  // fMP4 pieces and must not become download candidates.
  return visible.slice(0, limit).map(entry => entry.item)
}

interface YouTubePlaybackScope {
  pageUrl: string
  playbackPageUrl: string
  localMetadata: readonly { fingerprint: string; pageUrl: string }[]
  frameResources: readonly MediaResource[]
}

/** A manifest can be marked protected before the player attaches MediaKeys. */
export function hasProtectedYouTubeManifest(
  pageUrl: string,
  localMetadata: Iterable<{ fingerprint: string; pageUrl: string }>,
  resources: ReadonlyMap<string, MediaResource>,
  frameResources: ReadonlyMap<string, MediaResource>,
): boolean {
  for (const manifest of localMetadata) {
    if ((resources.get(manifest.fingerprint)?.drmProtected || frameResources.get(manifest.fingerprint)?.drmProtected)
      && sameSiteVideoIdentity(manifest.pageUrl, pageUrl)) return true
  }
  return false
}

export function refreshedYouTubeFrameResource(
  current: MediaResource | undefined,
  resource: MediaResource,
  framePageUrl: string,
  sourceFramePageUrl = resource.pageUrl || '',
): MediaResource | undefined {
  if (!current || current.kind !== resource.kind || current.url !== resource.url || !resource.inspected
    || typeof resource.frameId !== 'number' || !Number.isInteger(resource.frameId) || resource.frameId < 0
    || !resource.evidence?.includes('site_player_metadata')
    || !sameSiteVideoIdentity(current.pageUrl || '', framePageUrl)
    || !sameSiteVideoIdentity(sourceFramePageUrl, framePageUrl)) return
  const { requestHeaders: _headers, responseIdentity: _identity, replayContext: _replay, ...inspected } = resource
  return { ...inspected, pageUrl: sourceFramePageUrl }
}

function youtubeMetadataChoices(resources: MediaResource[], playback: PlaybackContext, scope: YouTubePlaybackScope, limit: number): MediaResource[] {
  if (!youtubePageVideoId(scope.pageUrl) || !sameSiteVideoIdentity(scope.playbackPageUrl, scope.pageUrl)
    || !playback.sourceUrls.some(source => source.startsWith(`blob:${httpOrigin(scope.pageUrl)}/`))) return []
  const protectedUrls = new Set(resources.filter(resource => resource.drmProtected).map(resourceFingerprint))
  const localUrls = new Set(scope.localMetadata
    .filter(item => sameSiteVideoIdentity(item.pageUrl, scope.pageUrl))
    .map(item => item.fingerprint))
  return compactResources(pruneExpiredResources([...scope.frameResources]).filter(resource => {
    const fingerprint = resourceFingerprint(resource)
    return localUrls.has(fingerprint)
      && sameSiteVideoIdentity(resource.pageUrl || '', scope.pageUrl)
      && resource.evidence?.includes('site_player_metadata')
      && (resource.kind === 'hls' || resource.kind === 'dash') && isYouTubeManifestUrl(resource.url, resource.kind)
      && !isMseMediaSliceUrl(resource.url)
      && !resource.drmProtected && !protectedUrls.has(fingerprint)
  }), limit)
}

/**
 * Resolve candidates for one concrete HTMLMediaElement playback session.
 *
 * Direct URLs match currentSrc. Blob/MSE resources must match bytes appended
 * to that player's SourceBuffer, or come from its local YouTube player metadata.
 */
export function playerPlaybackResources(
  resources: MediaResource[],
  playback: PlaybackContext | null,
  limit = 8,
  youtubeScope?: YouTubePlaybackScope,
): MediaResource[] {
  const msePlayback = Boolean(playback?.sourceUrls.some(source => source.startsWith('blob:')))
  if (msePlayback && playback) {
    const correlated = mseCorrelatedResources(resources, playback)
    if (!correlated.length && youtubeScope) return youtubeMetadataChoices(resources, playback, youtubeScope, limit)
    if (correlated.length <= 1) return correlated.slice(0, limit)
    // Fold child playlists into their correlated master manifest first so
    // master+variant pairs stay resolved without vanishing into ambiguity.
    const resolved = foldCorrelatedMasterFamily(correlated)
    if (resolved.length === 1) return resolved.slice(0, limit)
    // Allow multiple correlated renditions only when every entry belongs to
    // the same master/player/stream family; genuinely distinct videos sharing
    // a common init segment remain unresolved (`[]`).
    if (!shareSameStreamFamily(resolved)) return []
    return resolved.slice(0, limit)
  }
  return visiblePlaybackResources(
    resources,
    playback,
    limit,
    false,
  )
}

function frameKey(resource: Pick<MediaResource, 'frameId'>): string {
  const raw = resource.frameId as unknown
  if (raw === undefined || raw === null || raw === '') return 'unknown'
  const frameId = Number(raw)
  return Number.isInteger(frameId) && frameId >= 0 ? String(frameId) : 'unknown'
}

export function compactResources(resources: MediaResource[], limit = 40, separateFrames = false): MediaResource[] {
  const byKey = new Map<string, MediaResource>()
  const keyFor = (resource: MediaResource) => separateFrames
    ? `${resourceFingerprint(resource)}:frame:${frameKey(resource)}`
    : resourceFingerprint(resource)
  // 同一提示音的其他回报（如页面桥接）可能没有大小，按同一资源一起排除。
  const tinyAudio = new Set(resources.filter(isTinyUnplayedAudio).map(resource => tinyAudioKey(resource, separateFrames)))
  for (const rawResource of resources) {
    const canonicalUrl = canonicalMediaUrl(rawResource.url, rawResource.kind)
    const resource = canonicalUrl === rawResource.url
      ? rawResource
      : { ...rawResource, url: canonicalUrl, id: resourceId(canonicalUrl) }
    if (!isUsefulResource(resource)) continue
    if (tinyAudio.size && !resource.size && !playedByElement(resource) && tinyAudio.has(tinyAudioKey(resource, separateFrames))) continue
    const key = keyFor(resource)
    const previous = byKey.get(key)
    if (!previous) {
      byKey.set(key, resource)
      continue
    }
    const newer = (resource.seenAt || 0) >= (previous.seenAt || 0) ? resource : previous
    const older = newer === resource ? previous : resource
    const explicitCredentialClear = newer.replayContext?.request_id === ''
    const mergedHeaders = explicitCredentialClear
      ? (newer.requestHeaders ?? {})
      : (Object.keys(newer.requestHeaders || {}).length
        ? newer.requestHeaders
        : (Object.keys(older.requestHeaders || {}).length ? older.requestHeaders : newer.requestHeaders))
    const mergedReplayContext = {
      ...(older.replayContext || {}),
      ...(newer.replayContext || {}),
      ...(explicitCredentialClear
        ? { request_id: '' }
        : (newer.replayContext?.request_id || !older.replayContext?.request_id
          ? {}
          : { request_id: older.replayContext.request_id })),
    }
    const olderHashes = stringArray(older.playbackUrlHashes)
    const newerHashes = stringArray(newer.playbackUrlHashes)
    const mergedHashes = (olderHashes.length || newerHashes.length)
      ? [...new Set([...olderHashes, ...newerHashes])].slice(-512)
      : undefined
    byKey.set(key, {
      ...older,
      ...newer,
      ...(older.drmProtected || newer.drmProtected ? { drmProtected: true } : {}),
      ...(mergedHeaders !== undefined ? { requestHeaders: mergedHeaders } : {}),
      statusCode: newer.statusCode ?? older.statusCode,
      method: newer.method || older.method,
      evidence: [...new Set([...(older.evidence || []), ...(newer.evidence || [])])].slice(-16),
      owner: newer.owner || older.owner,
      audioUrl: newer.audioUrl || older.audioUrl,
      confidence: Math.max(boundedConfidence(older.confidence), boundedConfidence(newer.confidence)),
      replayContext: mergedReplayContext,
      variants: newer.variants?.length ? newer.variants : older.variants,
      renditionUrls: [...new Set([...(newer.renditionUrls || []), ...(older.renditionUrls || [])])].slice(0, 24),
      playbackUrls: [...new Set([...(newer.playbackUrls || []), ...(older.playbackUrls || [])])].slice(0, 48),
      playbackUrlHashes: mergedHashes,
      playbackPatterns: [...new Set([...(newer.playbackPatterns || []), ...(older.playbackPatterns || [])])].slice(0, 48),
      seenAt: Math.max(previous.seenAt || 0, resource.seenAt || 0),
    })
  }
  const result = [...byKey.values()]
  const childToParents = new Map<string, number[]>()
  result.forEach((item, parentIndex) => {
    const childUrls = [
      ...(item.variants || []).map(variant => variant.url),
      ...(item.renditionUrls || []),
    ]
    for (const childUrl of childUrls) {
      const fingerprint = separateFrames
        ? `${resourceFingerprint({ url: childUrl, kind: 'hls' })}:frame:${frameKey(result[parentIndex])}`
        : resourceFingerprint({ url: childUrl, kind: 'hls' })
      childToParents.set(fingerprint, [...(childToParents.get(fingerprint) || []), parentIndex])
    }
  })
  const refreshedParents = new Map<number, number>()
  const parentPlaybackUrls = new Map<number, string[]>()
  const parentPlaybackPatterns = new Map<number, string[]>()
  const parentPlaybackHashes = new Map<number, string[]>()
  for (const child of result) {
    const parents = childToParents.get(separateFrames
      ? `${resourceFingerprint(child)}:frame:${frameKey(child)}`
      : resourceFingerprint(child)) || []
    for (const parentIndex of parents) {
      parentPlaybackHashes.set(parentIndex, [...new Set([
        ...(parentPlaybackHashes.get(parentIndex) || []),
        ...stringArray(child.playbackUrlHashes),
      ])].slice(-512))
      refreshedParents.set(parentIndex, Math.max(
        refreshedParents.get(parentIndex) || 0,
        child.seenAt || 0,
      ))
      parentPlaybackUrls.set(parentIndex, [...new Set([
        ...(parentPlaybackUrls.get(parentIndex) || []),
        ...(child.playbackUrls || []),
      ])].slice(-48))
      parentPlaybackPatterns.set(parentIndex, [...new Set([
        ...(parentPlaybackPatterns.get(parentIndex) || []),
        ...(child.playbackPatterns || []),
      ])].slice(-48))
    }
  }
  const refreshed = result.map((item, index) => {
    const seenAt = Math.max(item.seenAt || 0, refreshedParents.get(index) || 0)
    const playbackUrls = [...new Set([
      ...(item.playbackUrls || []),
      ...(parentPlaybackUrls.get(index) || []),
    ])].slice(-48)
    const playbackPatterns = [...new Set([
      ...(item.playbackPatterns || []),
      ...(parentPlaybackPatterns.get(index) || []),
    ])].slice(-48)
    const currentHashes = stringArray(item.playbackUrlHashes)
    const playbackUrlHashes = [...new Set([
      ...currentHashes,
      ...(parentPlaybackHashes.get(index) || []),
    ])].slice(-512)
    return seenAt === item.seenAt
      && playbackUrls.length === (item.playbackUrls || []).length && playbackUrls.every((url, i) => url === item.playbackUrls![i])
      && playbackPatterns.length === (item.playbackPatterns || []).length && playbackPatterns.every((pattern, i) => pattern === item.playbackPatterns![i])
      && playbackUrlHashes.length === currentHashes.length && playbackUrlHashes.every((hash, i) => hash === currentHashes[i])
      && (item.playbackUrlHashes === undefined || Array.isArray(item.playbackUrlHashes))
      ? item
      : { ...item, seenAt, playbackUrls, playbackPatterns, playbackUrlHashes }
  })
  const childVariants = new Set<string>()
  for (const item of refreshed) {
    for (const url of [
      ...(item.variants || []).map(variant => variant.url),
      ...(item.renditionUrls || []),
    ]) {
      const fingerprint = resourceFingerprint({ url, kind: 'hls' })
      childVariants.add(separateFrames
        ? `${fingerprint}:frame:${frameKey(item)}`
        : fingerprint)
    }
  }
  return refreshed
    .filter(item => Boolean(item.variants?.length || item.renditionUrls?.length) || !childVariants.has(separateFrames
      ? `${resourceFingerprint(item)}:frame:${frameKey(item)}`
      : resourceFingerprint(item)))
    .sort((left, right) => resourceRank(right) - resourceRank(left) || right.seenAt - left.seenAt)
    .slice(0, limit)
}

export function visibleMediaResources(resources: MediaResource[], limit = 8, fallbackToFiles = true): MediaResource[] {
  const compact = compactResources(resources, 40)
  const video = compact.filter(item => ['hls', 'dash', 'media'].includes(item.kind))
  return (video.length || !fallbackToFiles ? video : compact).slice(0, limit)
}

export function classifyDownload(
  url: string,
  mimeType = '',
  filename = '',
  contentDisposition = '',
  browserDownload = false,
): ResourceKind | null {
  const mime = mimeType.toLowerCase()
  const suppliedName = filename.split(/[\\/]/).pop() || ''
  // onCreated 已证明用户正在保存文件，不再用嗅探网页响应的排除规则丢弃图片、导出数据和无扩展名文件。
  if (browserDownload) {
    return classifyResource(url, mimeType)
      || classifyResource(`https://download.invalid/${encodeURIComponent(suppliedName)}`, mimeType)
      || 'file'
  }
  const attachment = /^\s*attachment\b/i.test(contentDisposition)
  const suppliedIsImage = IMAGE_EXT.test(suppliedName)
  const suppliedIsDocument = DYNAMIC_DOCUMENT_EXT.test(suppliedName)
  const suppliedHasExtension = /\.[A-Za-z0-9]{1,10}(?:$|[?#])/.test(suppliedName)
  if (mime.startsWith('image/') || suppliedIsImage) return null
  // A browser DownloadItem alone is strong evidence for an actual download,
  // but pages also create DownloadItems for saved scripts and other passive
  // subresources. Keep those in the browser unless the server explicitly
  // marks the response as an attachment.
  if (!attachment && (PASSIVE_WEB_MIME.test(mime) || PASSIVE_WEB_EXT.test(url) || PASSIVE_WEB_EXT.test(suppliedName))) return null
  // Dynamic endpoints and nameless octet-stream bodies are common navigation
  // and ad targets. Attachment is the server saying this response is a file,
  // which is the same signal already used for JSON/script downloads.
  const urlLooksLikeFile = looksLikeDownloadFile(url)
  const concreteMime = isConcreteDownloadMime(mime)
  // A concrete zip/pdf/apk MIME is the server naming a file, same as
  // attachment. Leave octet-stream on PHP/ASP endpoints in the browser.
  if (!attachment && !concreteMime && DYNAMIC_DOCUMENT_EXT.test(url) && !urlLooksLikeFile && (!suppliedHasExtension || suppliedIsDocument)) return null
  if (!attachment && mime.includes('octet-stream') && !MEDIA_EXT.test(url) && !urlLooksLikeFile && (!suppliedHasExtension || suppliedIsDocument)) return null
  const classified = classifyResource(url, mimeType)
    || classifyResource(`https://download.invalid/${encodeURIComponent(filename)}`, mimeType)
  if (classified) return classified
  if (urlLooksLikeFile || looksLikeDownloadFile(suppliedName)) return 'file'
  const extension = filename.split(/[\\/]/).pop()?.match(/\.([A-Za-z0-9]{1,10})$/)?.[1]?.toLowerCase()
  if (extension && !['htm', 'html', 'xhtml'].includes(extension)) return 'file'
  if (mime && !mime.includes('text/html') && !mime.includes('application/xhtml')) return 'file'
  return null
}

export function resourceId(url: string): string {
  // Two independent 64-bit FNV-1a passes keep this synchronous for DOM/storage
  // keys while raising the identifier space from 32 to 128 bits. The complete
  // resourceFingerprint remains the authoritative Map key.
  const fnv64 = (value: string, offset: bigint): bigint => {
    let hash = offset
    for (let index = 0; index < value.length; index += 1) {
      hash ^= BigInt(value.charCodeAt(index))
      hash = BigInt.asUintN(64, hash * 1099511628211n)
    }
    return hash
  }
  const forward = fnv64(url, 14695981039346656037n)
  const reverse = fnv64([...url].reverse().join(''), 7809847782465536322n)
  return `${forward.toString(16).padStart(16, '0')}${reverse.toString(16).padStart(16, '0')}`
}

const LOCAL_INTENT_PREFIX = 'https://local-download.invalid/'

export async function localDownloadIntentUrl(url: string): Promise<string> {
  const key = /^(blob:|data:)/i.test(url) ? url.split('#', 1)[0] : url
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(key))
  return LOCAL_INTENT_PREFIX + [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, '0')).join('')
}

/** Drop observations from pages the user has left behind before rendering UI. */
export function pruneExpiredResources(resources: MediaResource[], now = Date.now()): MediaResource[] {
  return resources.filter(resource => Number.isFinite(resource.seenAt)
    && now - resource.seenAt < RESOURCE_CACHE_RETENTION_MS)
}

// 响应头和页面桥接分次到达。只暂存指纹，避免无大小的回报重新列出已过滤的提示音。
const recentTinyAudio = new Map<string, number>()

export function mergeResources(current: MediaResource[], incoming: MediaResource, limit = 100, separateFrames = false, pageUrl = incoming.pageUrl): MediaResource[] {
  const now = Date.now()
  if (incoming.kind === 'media' || incoming.kind === 'file') {
    const tiny = isTinyUnplayedAudio(incoming)
    if (tiny || recentTinyAudio.size) {
      // 页面脚本已按 frame 隔离，本地采集的记录没有浏览器分配的 tabId 和 frameId。
      const scope = separateFrames ? incoming.tabId : 'local'
      const key = resourceId(JSON.stringify([scope, pageIdentity(pageUrl), tinyAudioKey(incoming, separateFrames)]))
      const seenAt = recentTinyAudio.get(key)
      if (tiny) {
        recentTinyAudio.set(key, now)
        const oldest = recentTinyAudio.keys().next().value
        if (recentTinyAudio.size > 256 && oldest !== undefined) recentTinyAudio.delete(oldest)
      } else if (seenAt !== undefined) {
        if (!incoming.size && !playedByElement(incoming) && now >= seenAt && now - seenAt < RESOURCE_CACHE_RETENTION_MS) {
          return compactResources(pruneExpiredResources(current, now), limit, separateFrames)
        }
        recentTinyAudio.delete(key)
      }
    }
  }
  return compactResources(pruneExpiredResources([...current, incoming], now), limit, separateFrames)
}

export function shouldTakeover(input: {
  url: string
  sourcePageUrl?: string
  size?: number
  mimeType?: string
  filename?: string
  enabled: boolean
  minimumBytes: number
  excludedHosts: string[]
  explicitClick?: boolean
  strongEvidence?: boolean
  localBrowserDownload?: boolean
  altBypass?: boolean
  ctrlForce?: boolean
}): boolean {
  if (input.altBypass) return false
  // OAuth and account-login navigations must never be pre-empted, even when a
  // stale intent or Ctrl click is present. This is a second boundary behind
  // the content-script filter because old session intents can survive briefly.
  if (isAuthenticationNavigation(input.url)) return false
  try {
    const url = new URL(input.url)
    const supported = ['http:', 'https:'].includes(url.protocol)
      || (input.localBrowserDownload === true && ['blob:', 'data:'].includes(url.protocol))
    if (!supported) return false
    if (input.ctrlForce) return true
    if (!input.enabled || (!input.explicitClick && !input.strongEvidence)) return false
    const hosts = [url.hostname, hostnameOf(input.sourcePageUrl || '')].filter(Boolean)
    if (hosts.some(host => isExcludedHost(host, input.excludedHosts))) return false
  } catch {
    return false
  }
  // Like IDM/AB, an unknown Content-Length is eligible. A known small file is
  // left in the browser so favicons and tiny export responses are not captured.
  if (input.minimumBytes > 0 && Number(input.size) > 0 && Number(input.size) < input.minimumBytes) return false
  return true
}

export function isSiteHostExcluded(host: string, excludedHosts: string[]): boolean {
  return Boolean(host) && isExcludedHost(host, excludedHosts)
}

export function pageIdentity(value = ''): string {
  if (!value) return ''
  try {
    const url = new URL(value)
    url.hash = ''
    return url.href
  } catch {
    return value.split('#', 1)[0]
  }
}

export function pageResourceKey(tabId: number, pageUrl = ''): string {
  const page = pageIdentity(pageUrl)
  if (tabId >= 0) return page ? `resources:tab:${tabId}:page:${resourceId(page)}` : `resources:tab:${tabId}`
  return `resources:page:${resourceId(page || 'global')}`
}

/**
 * Keep a frame's resource view separate from sibling iframes when the
 * background service returns the page cache.  The cache itself intentionally
 * stays page-scoped so the popup can show every media source, but an overlay
 * inside an iframe must not see a sibling player's MSE manifest and bind the
 * wrong floating button to it.
 *
 * A resource without frame evidence is retained for the top frame.  This is
 * needed for media discovered by page scripts/performance entries that were
 * reported before webRequest supplied a frame id.
 */
export function resourceBelongsToFrame(resource: Pick<MediaResource, 'frameId'>, frameId: number): boolean {
  const target = Number(frameId)
  if (!Number.isInteger(target) || target < 0) return true
  const raw = resource.frameId as unknown
  if (raw === undefined || raw === null || raw === '') return target === 0
  const observed = Number(raw)
  if (target === 0) return !Number.isInteger(observed) || observed === 0
  return observed === target
}

const UNSAFE_REPLAY_HEADERS = new Set([
  'accept-encoding', 'connection', 'content-length', 'cookie', 'host', 'keep-alive',
  'proxy-authenticate', 'proxy-authorization', 'range', 'te', 'trailer',
  'transfer-encoding', 'upgrade', 'proxy-connection', '__proto__', 'constructor', 'prototype',
])

// As sensitive as cookies, so they follow the same per-site authorization.
const CREDENTIAL_HEADER = /^(?:authorization|api-?key|x-api-?key|x-auth(?:-.*)?)$|token/i

/**
 * Headers safe to replay. Credential headers (Authorization, API keys, *token*)
 * are kept only when `allowCredentials` says the user authorized this site,
 * the same consent `authorizedCookieHosts` gives to cookies.
 */
export function replayableRequestHeaders(
  values: Record<string, string> | undefined,
  allowCredentials: boolean,
): Record<string, string> {
  const result: Record<string, string> = {}
  const connectionFields = new Set<string>()
  const entries = Object.entries(values || {})
  for (const [name, value] of entries) {
    if (name.toLowerCase() !== 'connection') continue
    if (typeof value !== 'string' || value.length > 32 * 1024) return result
    for (const field of value.split(',')) connectionFields.add(field.trim().toLowerCase())
  }
  let total = 0
  for (const [rawName, rawValue] of entries.slice(0, 64)) {
    const name = rawName.toLowerCase()
    if (!/^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(rawName) || UNSAFE_REPLAY_HEADERS.has(name) || connectionFields.has(name)) continue
    if (!allowCredentials && CREDENTIAL_HEADER.test(name)) continue
    if (typeof rawValue !== 'string' || rawValue.length > 32 * 1024 || /[^\t\x20-\x7e\x80-\xff]/.test(rawValue)) continue
    const value = rawValue.trim()
    if (!value || total + name.length + value.length > 32 * 1024) continue
    total += name.length + value.length
    result[name] = value
  }
  return result
}

export function resourceRequestIdentity(
  resource: Pick<MediaResource, 'pageUrl' | 'requestHeaders'>,
  fallbackUserAgent = '',
): { referer: string; origin: string; userAgent: string } {
  const captured = Object.fromEntries(
    Object.entries(resource.requestHeaders || {}).map(([name, value]) => [name.toLowerCase(), String(value || '')]),
  )
  const pageOrigin = httpOrigin(resource.pageUrl || '')
  return {
    // Media access context belongs to the page in the browser address bar,
    // never to the manifest/CDN host.  Captured headers are only a fallback
    // for handoffs where no tab/page URL was available.
    referer: resource.pageUrl || captured.referer || '',
    origin: pageOrigin || captured.origin || '',
    userAgent: captured['user-agent'] || fallbackUserAgent,
  }
}

/** Canonical host form used by popup settings and the takeover boundary. */
export function normalizeHost(value = ''): string {
  const raw = String(value || '').trim().toLowerCase()
  if (!raw) return ''
  const normalizeHostname = (host: string) =>
    host.replace(/^(?:\*\.|\.+)+/, '').replace(/^www\./, '').replace(/\.+$/, '')
  if (raw.includes('://')) {
    try {
      const sanitized = raw.replace(/^(https?:\/\/)(?:\*\.|\.+)+/i, '$1')
      const parsed = new URL(sanitized)
      if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return ''
      return normalizeHostname(parsed.hostname)
    } catch {
      return ''
    }
  }
  const cleaned = raw.replace(/^(?:\*\.|\.+)+/, '')
  if (!cleaned) return ''
  if (!cleaned.startsWith('[') && (cleaned.match(/:/g) || []).length >= 2 && /^[0-9a-f:.]+$/i.test(cleaned)) {
    try {
      return normalizeHostname(new URL(`https://[${cleaned}]`).hostname)
    } catch {
      return ''
    }
  }
  if (/^[a-z][a-z0-9+.-]*:/i.test(cleaned) && !/^[^/:?#]+:\d+(?:[/?#]|$)/.test(cleaned)) {
    return ''
  }
  try {
    return normalizeHostname(new URL(`https://${cleaned}`).hostname)
  } catch {
    return normalizeHostname(cleaned.split(/[/?#]/, 1)[0].replace(/:\d+$/, ''))
  }
}

export function normalizeExcludedHosts(values: unknown): string[] {
  if (!Array.isArray(values)) return []
  return [...new Set(values.map(value => normalizeHost(String(value || ''))).filter(Boolean))].slice(0, 256)
}

function hostnameOf(value: string): string {
  return normalizeHost(value)
}

export function isExcludedHost(value: string, excludedHosts: string[]): boolean {
  const host = normalizeHost(value)
  if (!host) return false
  return excludedHosts.some(value => {
    const rule = normalizeHost(value)
    return Boolean(rule && (host === rule || host.endsWith(`.${rule}`)))
  })
}

/** Preserve the request identity the browser actually sent to one origin. */
export function capturedRequestIdentity(
  requestHeaders: Record<string, string> | undefined,
  fallbackUserAgent = '',
): { referer: string; origin: string; userAgent: string } {
  const captured = Object.fromEntries(
    Object.entries(requestHeaders || {}).map(([name, value]) => [name.toLowerCase(), String(value || '')]),
  )
  return {
    referer: captured.referer || '',
    origin: captured.origin || '',
    userAgent: captured['user-agent'] || fallbackUserAgent,
  }
}

function validClickIdentity(value?: number): number | undefined {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0 ? value : undefined
}

function sameOriginOnlyReferrer(pageUrl: string, referrer: string): boolean {
  if (!pageUrl || !referrer) return false
  try {
    const page = new URL(pageUrl)
    const ref = new URL(referrer)
    if (!['http:', 'https:'].includes(page.protocol) || !['http:', 'https:'].includes(ref.protocol)) return false
    return page.origin === ref.origin && (ref.pathname === '' || ref.pathname === '/') && !ref.search
  } catch {
    return false
  }
}

function urlLeafFilename(value: string): string {
  try {
    const leaf = decodeURIComponent(new URL(value).pathname.split('/').pop() || '').trim().toLowerCase()
    return leaf.includes('.') ? leaf : ''
  } catch {
    return ''
  }
}

export function matchesDownloadClick(
  intent: DownloadClickIntent,
  download: { url: string; finalUrl?: string; referrer?: string; chainUrls?: string[]; tabId?: number; frameId?: number },
  now = Date.now(),
): boolean {
  if (isAuthenticationNavigation(intent.href)
    || [download.url, download.finalUrl, ...(download.chainUrls || [])].some(isAuthenticationNavigation)) return false
  const age = now - intent.at
  if (age < 0 || age > 7000) return false
  const intentTabId = validClickIdentity(intent.tabId)
  const downloadTabId = validClickIdentity(download.tabId)
  const intentFrameId = validClickIdentity(intent.frameId)
  const downloadFrameId = validClickIdentity(download.frameId)
  const sameTab = intentTabId !== undefined && downloadTabId !== undefined && intentTabId === downloadTabId
  if (sameTab && intentFrameId !== undefined && downloadFrameId !== undefined && intentFrameId !== downloadFrameId) return false
  const permittedNewTab = Boolean(intent.opensNewTab)
  if (intentTabId !== undefined && downloadTabId !== undefined && !sameTab && !permittedNewTab) return false
  const tabCompatible = sameTab || permittedNewTab || intentTabId === undefined || downloadTabId === undefined
  const samePage = Boolean(intent.pageUrl && download.referrer
    && stripHash(intent.pageUrl) === stripHash(download.referrer))
  const originOnlyReferrer = !samePage && sameOriginOnlyReferrer(intent.pageUrl || '', download.referrer || '')
  // Positive evidence only: same page referrer, or same tab (Chrome often omits
  // DownloadItem.referrer but still exposes the initiating tab via webRequest).
  // Missing both is not enough to claim an unrelated generated download.
  const linked = samePage || sameTab
  if (intent.href) {
    const clicked = stripHash(intent.href)
    const page = intent.pageUrl ? stripHash(intent.pageUrl) : ''
    // Same-page anchors (# / page-local href) are not concrete download targets.
    // Keep generic same-page matching for those; only hard-fail concrete hrefs
    // that clearly point at a different tab.
    const pageLocalHref = Boolean(page && clicked === page)
    if (!pageLocalHref) {
      const candidates = [download.url, download.finalUrl, ...(download.chainUrls || [])]
        .filter((value): value is string => Boolean(value))
      const exact = candidates.some(value => stripHash(value) === clicked)
      // Exact gateway/CDN match: allow when tabs are compatible, even if Chrome
      // left referrer empty or truncated it to origin-only via Referrer-Policy / initiator.
      if (exact && (sameTab || permittedNewTab || !intent.pageUrl || !download.referrer || samePage || originOnlyReferrer)) return true
      // A local URL digest has no redirect chain. Its Alt/Insert state belongs
      // only to that export, even if a second file is created by the same page.
      if (exact || clicked.startsWith(LOCAL_INTENT_PREFIX)) return false
      // Many download buttons open a short-lived gateway URL, then the browser
      // reports only the final CDN file. Require same-tab or same-page evidence
      // so a random background download is never claimed. A watch/play page
      // href is not a download gateway: pairing it with a later zip would
      // steal an ordinary click.
      if (linked && tabCompatible && age <= 2500
        && (intent.controlHint || isLikelyDownloadUrl(intent.href))) return true
      // Chrome Alt+Click on a redirected mirror link (e.g. cdimage.debian.org -> mirror)
      // can drop tabId (-1) and truncate referrer to origin-only. Preserve the user's
      // Alt bypass when the redirected target keeps the same filename in the click window.
      if (intent.altBypass && tabCompatible && age <= 2500
        && (!download.referrer || samePage || originOnlyReferrer)) {
        const clickedLeaf = urlLeafFilename(intent.href)
        if (clickedLeaf && candidates.some(value => urlLeafFilename(value) === clickedLeaf)) return true
      }
      return false
    }
  }
  if (intent.generic) {
    // Generic/button clicks have no concrete href. Prefer same-page evidence.
    // Chrome may omit referrer: allow only download-looking controls on the same
    // tab, never a bare "any click on this tab" claim.
    const limit = intent.ctrlForce ? 7000 : intent.controlHint ? DOWNLOAD_CONTROL_WINDOW_MS : 2500
    const genericLinked = samePage || (Boolean(intent.controlHint) && sameTab)
    return age <= limit && genericLinked && tabCompatible
  }
  return age <= 3000 && samePage && tabCompatible
}

function stripHash(value: string): string {
  try {
    const url = new URL(value)
    url.hash = ''
    return url.href
  } catch {
    return value.split('#', 1)[0]
  }
}
