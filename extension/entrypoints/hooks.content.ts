import { copyHttpBufferSource, inheritHttpBufferSource } from '../lib/blobOwnership'
import { detectManifestKind, isMediaResponseStatus, manifestMimeType, shouldInspectManifestResponse, shouldReportMediaResponse } from '../lib/manifestSniff'
import { hlsWorkerChunkKey, hlsWorkerOutputBuffers } from '../lib/hlsWorkerOwnership'
import { inspectHlsResource } from '../lib/hlsInspection'
import { inspectDashResource } from '../lib/dashInspection'
import { startMainBridge } from '../lib/pageBridge'
import { observeLocalExports } from '../lib/localExport'
import type { MediaResource } from '../lib/resources'
import { SITE_RESPONSE_LIMIT, extractBilibiliPlayinfo, sameSiteVideoIdentity, shouldInspectSiteResponse, siteManifestCandidates } from '../lib/siteManifest'
import { responseIdentity } from '../lib/requestChain'

export default defineContentScript({
  matches: ['<all_urls>'],
  allFrames: true,
  matchAboutBlank: true,
  matchOriginAsFallback: true,
  world: 'MAIN',
  runAt: 'document_start',
  main() {
    const bridge = startMainBridge()
    const localExports = typeof HTMLAnchorElement !== 'undefined' ? observeLocalExports(bridge) : undefined
    if (localExports) {
      // Detached anchors never bubble to window. Blob downloads must be
      // claimed during dispatch, before the page can revoke the object URL.
      const click = HTMLAnchorElement.prototype.click
      Reflect.set(HTMLAnchorElement.prototype, 'click', function (this: HTMLAnchorElement) {
        if (!(this instanceof HTMLAnchorElement) || !this.hasAttribute('download')
          || !navigator.userActivation.isActive) return click.call(this)
        let activation: Event | undefined
        const observe = (event: MouseEvent) => {
          activation = event
          if (!this.isConnected) localExports.intercept(event, this)
        }
        this.addEventListener('click', observe, { once: true })
        try {
          click.call(this)
        } finally {
          this.removeEventListener('click', observe)
        }
        if (import.meta.env.FIREFOX && activation && !activation.defaultPrevented && this.hasAttribute('download')
          && this.origin === location.origin && /^https?:$/.test(this.protocol)) {
          bridge.dispatch(window, bridge.events.download, {
            detail: JSON.stringify({ href: this.href, filename: this.download }),
          })
        }
      })
    }
    // Exact byte-for-byte ownership is used only for Blob/File download replay.
    // Partial/transformed MSE buffers live in mseBufferSources below so media
    // correlation can stay permissive without making unsafe download claims.
    const bufferSources = new WeakMap<object, string>()
    const mseBufferSources = new WeakMap<object, string>()
    const mixedMseBuffers = new WeakSet<object>()
    const mediaSourceBlobs = new WeakMap<object, string>()
    const sourceBufferOwners = new WeakMap<object, object>()
    const responsePages = new WeakMap<Response, string>()
    type BodyObservation = { observed: boolean }
    const responseBodies = new WeakMap<Response, BodyObservation>()
    const bodyObservationFor = (response: Response): BodyObservation => {
      let observation = responseBodies.get(response)
      if (!observation) {
        observation = { observed: false }
        responseBodies.set(response, observation)
      }
      return observation
    }
    const sourcePageUrl = () => location.href.split('#', 1)[0]
    const initialSsrPageUrl = sourcePageUrl()
    let lastObservedPageUrl = initialSsrPageUrl
    const pendingInspections = new Map<() => void, string>()
    const cancelObsoleteInspections = (_preserveSameVideoFrom?: string) => {
      const pageUrl = sourcePageUrl()
      for (const [cancel, owner] of pendingInspections) {
        if (owner === pageUrl) continue
        if (sameSiteVideoIdentity(owner, pageUrl)) {
          pendingInspections.set(cancel, pageUrl)
          continue
        }
        cancel()
      }
    }
    const pendingResources: Array<{ url: string; mimeType: string; audioUrl?: string; inspection?: Partial<MediaResource>; siteVideoId?: string; sourcePageUrl: string; responseIdentity?: Record<string, string> }> = []
    type MediaOwnershipPurpose = 'mse' | 'download'
    const pendingMse: Array<{ blobUrl: string; mediaUrl: string; purpose: MediaOwnershipPurpose; sourcePageUrl: string }> = []
    const mseReportTimes = new Map<string, { mediaUrl: string; purpose: MediaOwnershipPurpose; at: number }>()
    const MSE_REPORT_INTERVAL_MS = 300
    const migrateSameVideoBuffers = (previousPage: string, nextPage: string) => {
      if (!previousPage || !nextPage || previousPage === nextPage) return false
      if (!sameSiteVideoIdentity(previousPage, nextPage)) return false
      for (const item of pendingResources) {
        if (item.sourcePageUrl === previousPage) item.sourcePageUrl = nextPage
      }
      for (const item of pendingMse) {
        if (item.sourcePageUrl === previousPage) item.sourcePageUrl = nextPage
      }
      cancelObsoleteInspections(previousPage)
      return true
    }
    const matchesActivePage = (pageUrl: string, allowSameSiteVideo = false) => {
      const active = sourcePageUrl()
      return pageUrl === active || (allowSameSiteVideo && sameSiteVideoIdentity(pageUrl, active))
    }
    const report = (url: unknown, mimeType = '', inspection?: Partial<MediaResource>, siteVideoId?: string, pageUrl = sourcePageUrl(), identity?: Record<string, string>, audioUrl?: string) => {
      if (!matchesActivePage(pageUrl, true)) return
      const effectivePageUrl = sourcePageUrl()
      if (typeof url !== 'string') return
      if (!siteVideoId && !shouldReportMediaResponse(url, mimeType)) return
      const resolvedAudioUrl = audioUrl || inspection?.audioUrl
      const detail = {
        url,
        mimeType,
        ...(resolvedAudioUrl ? { audioUrl: resolvedAudioUrl } : {}),
        ...(inspection !== undefined ? { inspection } : {}),
        ...(siteVideoId !== undefined ? { siteVideoId } : {}),
        sourcePageUrl: effectivePageUrl,
        ...(identity ? { responseIdentity: identity } : {}),
      }
      const previous = pendingResources.findIndex(item => item.url === url)
      if (previous >= 0) {
        if (matchesActivePage(pendingResources[previous].sourcePageUrl, true) && pendingResources[previous].inspection) {
          detail.inspection ||= pendingResources[previous].inspection
        }
        pendingResources.splice(previous, 1)
      }
      pendingResources.push(detail)
      if (pendingResources.length > 200) pendingResources.shift()
      bridge.dispatch(window, bridge.events.resource, { detail: JSON.stringify(detail) })
    }
    const reportMse = (blobUrl: string, mediaUrl: string, purpose: MediaOwnershipPurpose = 'mse') => {
      if (!blobUrl.startsWith('blob:') || !/^https?:/i.test(mediaUrl)) return
      // 同一个响应的重复 append 可以合并，新片段 URL 必须保留，不能被限频丢掉。
      const now = Date.now()
      const last = mseReportTimes.get(blobUrl)
      if (last?.mediaUrl === mediaUrl && last.purpose === purpose && now - last.at < MSE_REPORT_INTERVAL_MS) return
      mseReportTimes.set(blobUrl, { mediaUrl, purpose, at: now })
      if (mseReportTimes.size > 64) {
        for (const [key, reportedAt] of mseReportTimes) {
          if (now - reportedAt.at > 60_000) mseReportTimes.delete(key)
        }
      }
      const existing = pendingMse.findIndex(item => item.blobUrl === blobUrl
        && item.mediaUrl === mediaUrl && item.purpose === purpose)
      if (existing >= 0) pendingMse.splice(existing, 1)
      const detail = { blobUrl, mediaUrl, purpose, sourcePageUrl: sourcePageUrl() }
      pendingMse.push(detail)
      if (pendingMse.length > 48) pendingMse.shift()
      bridge.dispatch(window, bridge.events.mse, { detail: JSON.stringify(detail) })
    }
    const reportSiteManifests = (url: string, body: unknown, pageUrl: string) => {
      if (!matchesActivePage(pageUrl, true)) return
      const activePageUrl = sourcePageUrl()
      for (const candidate of siteManifestCandidates(url, activePageUrl, body)) {
        report(candidate.url, candidate.mimeType, candidate.inspection, candidate.videoId, activePageUrl, undefined, candidate.audioUrl)
      }
    }
    const scanPageSiteMetadata = () => {
      const pageUrl = sourcePageUrl()
      // SSR `window.__playinfo__` belongs strictly to the initial document URL;
      // Bilibili SPA `pushState` leaves stale `__playinfo__` on `window` when switching videos.
      if (!sameSiteVideoIdentity(initialSsrPageUrl, pageUrl)) return
      try {
        const playinfo = (window as unknown as { __playinfo__?: unknown }).__playinfo__
        if (!playinfo) return
        for (const candidate of extractBilibiliPlayinfo(pageUrl, playinfo)) {
          report(candidate.url, candidate.mimeType, candidate.inspection, candidate.videoId, pageUrl, undefined, candidate.audioUrl)
        }
      } catch {}
    }
    const inspectManifestResponse = async (response: Response, mimeType: string, pageUrl: string, observation: BodyObservation) => {
      const siteResponse = shouldInspectSiteResponse(response.url, pageUrl, mimeType)
      if (!siteResponse && !shouldInspectManifestResponse(response.url, mimeType)) return
      const body = response.body
      if (!body) return
      const reader = body.getReader()
      const chunks: Uint8Array[] = []
      let total = 0
      let complete = false
      let cancelled = false
      const cancel = () => {
        if (cancelled) return
        cancelled = true
        pendingInspections.delete(cancel)
        // 只释放插件的克隆分支；tee 的取消回执可能等到播放器读完，不能等待。
        void reader.cancel().catch(() => undefined)
      }
      pendingInspections.set(cancel, pageUrl)
      try {
        while (!cancelled && !observation.observed && matchesActivePage(pageUrl, true) && total <= SITE_RESPONSE_LIMIT) {
          const next = await reader.read()
          if (next.done) { complete = true; break }
          if (!next.value) continue
          const value = next.value instanceof Uint8Array ? next.value : new Uint8Array(next.value)
          total += value.byteLength
          if (total > SITE_RESPONSE_LIMIT) break
          chunks.push(value)
        }
        if (cancelled || !total || !complete || observation.observed || !matchesActivePage(pageUrl, true)) return
        const prefix = new TextDecoder().decode(
          (() => {
            const bytes = new Uint8Array(total)
            let offset = 0
            chunks.forEach(chunk => { bytes.set(chunk, offset); offset += chunk.byteLength })
            return bytes
          })(),
        )
        await inspectTextBody(response.url, prefix, sourcePageUrl(), responseIdentity(name => response.headers.get(name)), observation)
      } catch {
        return
      } finally {
        cancel()
      }
    }
    const reportManifest = async (url: string, kind: 'hls' | 'dash', text: string, pageUrl: string, identity?: Record<string, string>) => {
      if (!matchesActivePage(pageUrl, true)) return
      const activePageUrl = sourcePageUrl()
      // 使用播放器成功取得的正文。禁止为子清单另发无页面凭据的 fetch。
      const fetcher = async (requested: string) => {
        if (requested !== url) throw new Error('Child manifest not observed yet')
        return new Response(text, { headers: { 'content-type': manifestMimeType(kind) } })
      }
      const inspection = kind === 'hls'
        ? await inspectHlsResource({ url }, fetcher)
        : await inspectDashResource({ url }, fetcher)
      report(url, manifestMimeType(kind), inspection || undefined, undefined, activePageUrl, identity)
    }
    const inspectTextBody = async (url: string, text: string, pageUrl: string, identity: Record<string, string>, observation?: BodyObservation) => {
      if (observation?.observed || text.length > SITE_RESPONSE_LIMIT || !matchesActivePage(pageUrl, true)) return
      const activePageUrl = sourcePageUrl()
      if (shouldInspectSiteResponse(url, activePageUrl, identity['content-type'])) {
        if (observation) observation.observed = true
        reportSiteManifests(url, text, activePageUrl)
        return
      }
      const kind = detectManifestKind(text.slice(0, 16 * 1024))
      if (!kind) return
      if (observation) observation.observed = true
      await reportManifest(url, kind, text, activePageUrl, identity)
    }
    const inspectReadBody = async (url: string, body: unknown, pageUrl: string, identity: Record<string, string>, observation?: BodyObservation) => {
      if (observation?.observed || !matchesActivePage(pageUrl, true) || !/^https?:\/\//i.test(url)) return
      let bytes: Uint8Array | undefined
      let blob: Blob | undefined
      if (body instanceof ArrayBuffer) bytes = new Uint8Array(body)
      else if (ArrayBuffer.isView(body)) bytes = new Uint8Array(body.buffer, body.byteOffset, body.byteLength)
      else if (body instanceof Blob) blob = body
      const size = bytes?.byteLength ?? blob?.size ?? 0
      if (!size || size > SITE_RESPONSE_LIMIT) return
      const prefix = bytes ? new TextDecoder().decode(bytes.subarray(0, 16 * 1024)) : await blob!.slice(0, 16 * 1024).text()
      const kind = detectManifestKind(prefix)
      if (!kind || !matchesActivePage(pageUrl, true)) return
      const text = bytes ? new TextDecoder().decode(bytes) : await blob!.text()
      await inspectTextBody(url, text, sourcePageUrl(), identity, observation)
    }
    let blobSliceInstalled = false
    const installBlobSliceHook = () => {
      if (blobSliceInstalled) return
      blobSliceInstalled = true
      try {
        // Fetch-then-save helpers often slice a downloaded Blob to retag MIME.
        // Do not patch slice until an HTTP-backed Blob exists: Chrome also
        // slices in-memory media blobs while playing the overlay smoke fixture.
        const blobSlice = Blob.prototype.slice
        Blob.prototype.slice = function (this: Blob, ...args: Parameters<Blob['slice']>) {
          const value = blobSlice.apply(this, args)
          try {
            if (this && typeof this === 'object') {
              copyHttpBufferSource(this, value, object => bufferSources.get(object), rememberBufferSource)
            }
          } catch {}
          return value
        }
      } catch {
        // Frozen Blob.slice only disables sliced-blob download correlation.
      }
    }
    const rememberBufferSource = (value: unknown, sourceUrl: string) => {
      if (!sourceUrl || (!value || (typeof value !== 'object' && typeof value !== 'function'))) return
      bufferSources.set(value as object, sourceUrl)
      if (ArrayBuffer.isView(value)) bufferSources.set(value.buffer, sourceUrl)
      if (/^https?:\/\//i.test(sourceUrl)) installBlobSliceHook()
    }
    const rememberMseBufferSource = (value: unknown, sourceUrl: string) => {
      if (!sourceUrl || (!value || (typeof value !== 'object' && typeof value !== 'function'))) return
      mseBufferSources.set(value as object, sourceUrl)
      if (ArrayBuffer.isView(value)) mseBufferSources.set(value.buffer, sourceUrl)
    }
    try {
      const decrypt = SubtleCrypto.prototype.decrypt
      SubtleCrypto.prototype.decrypt = async function (algorithm, key, data) {
        const source = mseBufferSources.get(data) || bufferSources.get(data)
          || (ArrayBuffer.isView(data) ? mseBufferSources.get(data.buffer) || bufferSources.get(data.buffer) : '')
        const value = await decrypt.call(this, algorithm, key, data)
        // 解密改变了响应正文，只传递播放器归属，不能用于重放 Blob 下载。
        if (source) rememberMseBufferSource(value, source)
        return value
      }
    } catch {
      // 非安全上下文或冻结原型不影响页面原有解密和网络识别。
    }
    try {
      const OriginalBlob = window.Blob
      window.Blob = class extends OriginalBlob {
        constructor(parts?: BlobPart[], options?: BlobPropertyBag) {
          super(parts as BlobPart[], options)
          const source = inheritHttpBufferSource(parts as unknown[], value => bufferSources.get(value))
          if (source) rememberBufferSource(this, source)
        }
      } as typeof Blob
      const OriginalFile = window.File
      window.File = class extends OriginalFile {
        constructor(parts: BlobPart[], name: string, options?: FilePropertyBag) {
          super(parts, name, options)
          const source = inheritHttpBufferSource(parts as unknown[], value => bufferSources.get(value))
          if (source) rememberBufferSource(this, source)
        }
      } as typeof File
    } catch {
      // Frozen Blob/File constructors only disable wrapped-buffer correlation.
    }
    try {
      const createObjectURL = URL.createObjectURL.bind(URL)
      URL.createObjectURL = function (object: Blob | MediaSource): string {
        const value = createObjectURL(object)
        try {
          if (typeof MediaSource !== 'undefined' && object instanceof MediaSource) {
            mediaSourceBlobs.set(object, value)
          } else {
            if ('size' in object) localExports?.remember(value, object)
            const source = bufferSources.get(object)
            // A page that fetched a server response into a Blob often starts
            // the browser download through this object URL. Preserve that
            // exact HTTP ownership separately from MSE playback ownership;
            // client-generated blobs have no source and are never reported.
            if (source) reportMse(value, source, 'download')
          }
        } catch {}
        return value
      }
    } catch {
      // Frozen URL.createObjectURL only disables blob: download correlation.
    }
    window.addEventListener(bridge.events.replay, () => {
      const activePage = sourcePageUrl()
      scanPageSiteMetadata()
      pendingResources.filter(event => event.sourcePageUrl === activePage || sameSiteVideoIdentity(event.sourcePageUrl, activePage))
        .forEach(event => {
          const normalized = event.sourcePageUrl === activePage ? event : { ...event, sourcePageUrl: activePage }
          bridge.dispatch(window, bridge.events.resource, { detail: JSON.stringify(normalized) })
        })
      pendingMse.filter(event => event.sourcePageUrl === activePage || sameSiteVideoIdentity(event.sourcePageUrl, activePage))
        .forEach(event => {
          const normalized = event.sourcePageUrl === activePage ? event : { ...event, sourcePageUrl: activePage }
          bridge.dispatch(window, bridge.events.mse, { detail: JSON.stringify(normalized) })
        })
    })
    if (typeof document !== 'undefined') {
      document.addEventListener('DOMContentLoaded', scanPageSiteMetadata)
      scanPageSiteMetadata()
    }
    for (const event of [bridge.events.navigation, 'popstate', 'hashchange']) {
      window.addEventListener(event, () => {
        const nextPage = sourcePageUrl()
        const preserved = migrateSameVideoBuffers(lastObservedPageUrl, nextPage)
        lastObservedPageUrl = nextPage
        if (!preserved) cancelObsoleteInspections()
        scanPageSiteMetadata()
      })
    }
    window.addEventListener('pagehide', () => {
      for (const cancel of pendingInspections.keys()) cancel()
    })
    try {
      const notifyNavigation = (previousPage: string) => queueMicrotask(() => {
        const nextPage = sourcePageUrl()
        migrateSameVideoBuffers(previousPage, nextPage)
        lastObservedPageUrl = nextPage
        bridge.dispatch(window, bridge.events.navigation)
      })
      for (const method of ['pushState', 'replaceState'] as const) {
        const original = history[method]
        history[method] = function (this: History, ...args: Parameters<History['pushState']>) {
          const beforePage = sourcePageUrl()
          const result = original.apply(this, args)
          const afterPage = sourcePageUrl()
          migrateSameVideoBuffers(beforePage, afterPage)
          lastObservedPageUrl = afterPage
          notifyNavigation(beforePage)
          return result
        } as History[typeof method]
      }
    } catch {
      // Frozen History methods only disable immediate SPA navigation signals;
      // popstate/hashchange and media events remain available.
    }
    try {
      const attachShadow = Element.prototype.attachShadow
      Element.prototype.attachShadow = function (init: ShadowRootInit) {
        const root = attachShadow.call(this, init)
        // A host can attach an open root after the isolated content script has
        // completed its initial DOM scan. Signal on the host itself so the
        // other world can recover it through composedPath without passing DOM
        // objects in CustomEvent.detail.
        bridge.dispatch(this, bridge.events.shadow, { bubbles: true, composed: true })
        return root
      }
    } catch {
      // Frozen prototypes only disable late ShadowRoot discovery.
    }
    // MSE libraries do not all consume fetch responses through arrayBuffer().
    // Record direct Response ownership immediately, but defer the expensive
    // global slice/stream-reader instrumentation until a page actually creates
    // a SourceBuffer. Most pages never use MSE and should pay no hot-path cost.
    const streamSources = new WeakMap<object, string>()
    const readerSources = new WeakMap<object, string>()
    try {
      const OriginalWorker = window.Worker
      window.Worker = class extends OriginalWorker {
        private mediaSources = new Map<string, string>()
        constructor(url: string | URL, options?: WorkerOptions) {
          super(url, options)
          // 注册在播放器之前；其 message 回调可立即通过微任务追加输出字节。
          this.addEventListener('message', event => {
            const key = hlsWorkerChunkKey(event.data)
            const source = key ? this.mediaSources.get(key) : ''
            if (!source) return
            hlsWorkerOutputBuffers(event.data).forEach(value => rememberMseBufferSource(value, source))
            if (event.data?.event === 'flush') this.mediaSources.delete(key!)
          })
        }
        override postMessage(message: any, transferOrOptions?: Transferable[] | StructuredSerializeOptions) {
          try {
            const key = hlsWorkerChunkKey(message)
            if (message?.cmd === 'demux' && key) {
              const bytes = message.data
              const source = mseBufferSources.get(bytes) || bufferSources.get(bytes)
                || (ArrayBuffer.isView(bytes) ? mseBufferSources.get(bytes.buffer) || bufferSources.get(bytes.buffer) : '')
              if (source) {
                this.mediaSources.set(key, source)
                while (this.mediaSources.size > 128) this.mediaSources.delete(this.mediaSources.keys().next().value!)
              }
            }
          } catch {}
          super.postMessage(message, transferOrOptions as StructuredSerializeOptions)
        }
      }
    } catch {
      // Frozen Worker constructors leave network sniffing available.
    }
    let bytePropagationInstalled = false
    const installBytePropagationHooks = () => {
      if (bytePropagationInstalled) return
      bytePropagationInstalled = true
      try {
        const blobArrayBuffer = Blob.prototype.arrayBuffer
        Blob.prototype.arrayBuffer = async function () {
          const value = await blobArrayBuffer.call(this)
          const source = bufferSources.get(this)
          if (source) rememberBufferSource(value, source)
          return value
        }
        // Player libraries commonly normalize or trim fetched bytes before
        // appendBuffer. Preserve MSE provenance across those copies, but never
        // upgrade a partial slice into exact download ownership.
        const arrayBufferSlice = ArrayBuffer.prototype.slice
        ArrayBuffer.prototype.slice = function (start?: number, end?: number) {
          const value = arrayBufferSlice.call(this, start, end)
          const source = mseBufferSources.get(this) || bufferSources.get(this)
          if (source) rememberMseBufferSource(value, source)
          return value
        }
        const typedArrayPrototype = Object.getPrototypeOf(Uint8Array.prototype) as {
          slice?: (start?: number, end?: number) => ArrayBufferView
          set: (source: ArrayLike<number>, offset?: number) => void
        }
        const typedArraySlice = typedArrayPrototype.slice
        if (typeof typedArraySlice === 'function') {
          typedArrayPrototype.slice = function (this: ArrayBufferView, start?: number, end?: number) {
            const value = typedArraySlice.call(this, start, end)
            const source = mseBufferSources.get(this) || bufferSources.get(this)
              || mseBufferSources.get(this.buffer) || bufferSources.get(this.buffer)
            if (source) rememberMseBufferSource(value, source)
            return value
          }
        }
        const typedArraySet = typedArrayPrototype.set
        typedArrayPrototype.set = function (this: ArrayBufferView, source: ArrayLike<number>, offset?: number) {
          const previous = mseBufferSources.get(this) || bufferSources.get(this)
            || mseBufferSources.get(this.buffer) || bufferSources.get(this.buffer)
          const incoming = mseBufferSources.get(source) || bufferSources.get(source)
            || (ArrayBuffer.isView(source) ? mseBufferSources.get(source.buffer) || bufferSources.get(source.buffer) : '')
          typedArraySet.call(this, source, offset)
          // 写入后的缓冲区不能再作为未修改 HTTP 响应用于 Blob 下载。
          bufferSources.delete(this); bufferSources.delete(this.buffer)
          if (previous && incoming && previous !== incoming) mixedMseBuffers.add(this.buffer)
          if (mixedMseBuffers.has(this.buffer)) {
            mseBufferSources.delete(this); mseBufferSources.delete(this.buffer)
          } else if (incoming || previous) rememberMseBufferSource(this, incoming || previous!)
        }
        const OriginalUint8Array = window.Uint8Array
        window.Uint8Array = new Proxy(OriginalUint8Array, {
          construct(target, args, newTarget) {
            const value = Reflect.construct(target, args, newTarget)
            const input = args[0]
            const source = mseBufferSources.get(input) || bufferSources.get(input)
              || (ArrayBuffer.isView(input) ? mseBufferSources.get(input.buffer) || bufferSources.get(input.buffer) : '')
            if (source) rememberMseBufferSource(value, source)
            return value
          },
        })
        const getReader = ReadableStream.prototype.getReader
        ReadableStream.prototype.getReader = function (this: ReadableStream<any>, ...args: any[]) {
          const reader = (getReader as any).apply(this, args)
          const source = streamSources.get(this)
          if (source) readerSources.set(reader, source)
          return reader
        } as typeof ReadableStream.prototype.getReader
        const patchReader = (prototype: any) => {
          if (!prototype?.read) return
          const read = prototype.read
          prototype.read = async function (...args: any[]) {
            const result = await read.apply(this, args)
            const source = readerSources.get(this)
            if (source && result && 'value' in result) rememberMseBufferSource(result.value, source)
            return result
          }
        }
        patchReader(globalThis.ReadableStreamDefaultReader?.prototype)
        patchReader(globalThis.ReadableStreamBYOBReader?.prototype)
      } catch {
        // Frozen prototypes disable only optional byte-copy correlation.
      }
    }
    try {
      const responseText = Response.prototype.text
      Response.prototype.text = async function () {
        const pageUrl = responsePages.get(this) || sourcePageUrl()
        const text = await responseText.call(this)
        // 不透明 URL/MIME 的清单仍会被播放器按文本读取；复用这次读取即可识别。
        if (isMediaResponseStatus(this.status) && /^https?:\/\//i.test(this.url)) {
          void inspectTextBody(this.url, text, pageUrl, responseIdentity(name => this.headers.get(name)), bodyObservationFor(this)).catch(() => undefined)
        }
        return text
      }
      const responseJson = Response.prototype.json
      Response.prototype.json = async function () {
        const pageUrl = responsePages.get(this) || sourcePageUrl()
        const value = await responseJson.call(this)
        try {
          const activePageUrl = sourcePageUrl()
          if (isMediaResponseStatus(this.status) && matchesActivePage(pageUrl, true)
            && shouldInspectSiteResponse(this.url, activePageUrl, this.headers.get('content-type') || '')) {
            const observation = bodyObservationFor(this)
            if (!observation.observed) {
              observation.observed = true
              reportSiteManifests(this.url, value, activePageUrl)
            }
          }
        } catch {}
        return value
      }
      const responseArrayBuffer = Response.prototype.arrayBuffer
      Response.prototype.arrayBuffer = async function () {
        const pageUrl = responsePages.get(this) || sourcePageUrl()
        const value = await responseArrayBuffer.call(this)
        rememberBufferSource(value, this.url)
        if (isMediaResponseStatus(this.status)) void inspectReadBody(this.url, value, pageUrl, responseIdentity(name => this.headers.get(name)), bodyObservationFor(this)).catch(() => undefined)
        return value
      }
      const responseBlob = Response.prototype.blob
      Response.prototype.blob = async function () {
        const pageUrl = responsePages.get(this) || sourcePageUrl()
        const value = await responseBlob.call(this)
        rememberBufferSource(value, this.url)
        if (isMediaResponseStatus(this.status)) void inspectReadBody(this.url, value, pageUrl, responseIdentity(name => this.headers.get(name)), bodyObservationFor(this)).catch(() => undefined)
        return value
      }
      const responseBytes = Response.prototype.bytes
      if (typeof responseBytes === 'function') {
        Response.prototype.bytes = async function (this: Response) {
          const pageUrl = responsePages.get(this) || sourcePageUrl()
          const value = await responseBytes.call(this)
          rememberBufferSource(value, this.url)
          if (isMediaResponseStatus(this.status)) void inspectReadBody(this.url, value, pageUrl, responseIdentity(name => this.headers.get(name)), bodyObservationFor(this)).catch(() => undefined)
          return value
        }
      }
      const responseClone = Response.prototype.clone
      Response.prototype.clone = function () {
        const value = responseClone.call(this)
        // Clones share one HTTP body observation; separate requests never do.
        responseBodies.set(value, bodyObservationFor(this))
        const pageUrl = responsePages.get(this)
        if (pageUrl !== undefined) responsePages.set(value, pageUrl)
        if (value.body) streamSources.set(value.body, value.url || this.url)
        return value
      }
    } catch {
      // Frozen Response prototypes disable only this optional ownership layer.
    }

    const originalFetch = window.fetch
    window.fetch = async function (...args) {
      const pageUrl = sourcePageUrl()
      const response = await originalFetch.apply(this, args)
      responsePages.set(response, pageUrl)
      if (!matchesActivePage(pageUrl, true) || !isMediaResponseStatus(response.status)) return response
      const activePageUrl = sourcePageUrl()
      responsePages.set(response, activePageUrl)
      const mimeType = response.headers.get('content-type') || ''
      report(response.url, mimeType, undefined, undefined, activePageUrl, responseIdentity(name => response.headers.get(name)))
      // Some live CDNs expose an extensionless URL and label the manifest as
      // octet-stream.  A bounded clone lets the isolated world classify it
      // immediately without buffering the real response or touching page
      // playback.  Ordinary MP4s are not cloned unless their URL has a
      // manifest-like hint.
      if (response.ok && (shouldInspectManifestResponse(response.url, mimeType)
        || shouldInspectSiteResponse(response.url, location.href, mimeType))) {
        try { void inspectManifestResponse(response.clone(), mimeType, activePageUrl, bodyObservationFor(response)).catch(() => undefined) } catch {
          // 锁定/不透明响应不能让页面已成功的 fetch 失败。
        }
      }
      if (response.body && response.url) streamSources.set(response.body, response.url)
      return response
    }
    const open = XMLHttpRequest.prototype.open
    const invokeOpen = open as unknown as (
      this: XMLHttpRequest,
      method: string,
      url: string | URL,
      async?: boolean,
      username?: string | null,
      password?: string | null,
    ) => void
    // 同一个 XHR 对象可以被重复 open()（轮询播放器就复用一个 XHR），而旧写法每次
    // open 都 addEventListener('load', …)：闭包互不相同、从不移除，复用对象最终会
    // 为一次响应触发 N 次上报，N 个闭包还一直跟着这个对象。改为每个对象只注册一次，
    // 并用 WeakMap 记住最近一次请求的 URL 作为 responseURL 的回退。
    const xhrRequestedUrls = new WeakMap<XMLHttpRequest, string>()
    const xhrPages = new WeakMap<XMLHttpRequest, string>()
    const instrumentedXhrs = new WeakSet<XMLHttpRequest>()
    try {
      const descriptor = Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype, 'response')
      if (descriptor?.get) {
        const response = descriptor.get
        Object.defineProperty(XMLHttpRequest.prototype, 'response', {
          ...descriptor,
          get(this: XMLHttpRequest) {
            const value = response.call(this)
            // hls.js 在 readyState=4 时就把响应转移到 Worker，load 事件已来不及建立归属。
            if (value instanceof ArrayBuffer || value instanceof Blob || ArrayBuffer.isView(value)) {
              rememberBufferSource(value, this.responseURL || xhrRequestedUrls.get(this) || '')
            }
            return value
          },
        })
      }
    } catch {}
    XMLHttpRequest.prototype.open = function (
      method: string,
      url: string | URL,
      async?: boolean,
      username?: string | null,
      password?: string | null,
    ) {
      xhrRequestedUrls.set(this, String(url))
      xhrPages.set(this, sourcePageUrl())
      if (!instrumentedXhrs.has(this)) {
        instrumentedXhrs.add(this)
        this.addEventListener('load', () => {
          const pageUrl = xhrPages.get(this)
          if (!pageUrl || !matchesActivePage(pageUrl, true) || !isMediaResponseStatus(this.status)) return
          const activePageUrl = sourcePageUrl()
          const responseUrl = this.responseURL || xhrRequestedUrls.get(this) || ''
          const mimeType = this.getResponseHeader('content-type') || ''
          const identity = responseIdentity(name => this.getResponseHeader(name))
          report(responseUrl, mimeType, undefined, undefined, activePageUrl, identity)
          if (this.status >= 200 && this.status < 300
            && shouldInspectSiteResponse(responseUrl, location.href, mimeType)) {
            try {
              if (this.responseType === 'json') reportSiteManifests(responseUrl, this.response, activePageUrl)
              else if (!this.responseType || this.responseType === 'text') reportSiteManifests(responseUrl, this.responseText, activePageUrl)
            } catch {}
          }
          if (this.status >= 200 && this.status < 300
            && (!this.responseType || this.responseType === 'text')) {
            try {
              const text = String(this.responseText || '')
              const kind = detectManifestKind(text.slice(0, 128 * 1024))
              if (kind && text.length <= 2 * 1024 * 1024) {
                void reportManifest(responseUrl, kind, text, activePageUrl, identity).catch(() => undefined)
              }
            } catch {
              // Binary XHR responses expose no responseText; fetch/MSE hooks
              // still provide the normal ownership evidence in that case.
            }
          }
          const response = this.response
          if (response && typeof response === 'object') {
            rememberBufferSource(response, responseUrl)
            if (this.status >= 200 && this.status < 300) {
              void inspectReadBody(responseUrl, response, activePageUrl, identity).catch(() => undefined)
            }
          }
        })
      }
      if (async === undefined) return invokeOpen.call(this, method, url)
      return invokeOpen.call(this, method, url, async, username, password)
    }

    // Associate bytes appended to one SourceBuffer with the MediaSource blob
    // used by a concrete video element. This recovers information hidden by
    // blob: currentSrc and lets the isolated content script distinguish two
    // simultaneous MSE players when their segment paths differ.
    if (typeof MediaSource !== 'undefined' && typeof SourceBuffer !== 'undefined') {
      try {
        const addSourceBuffer = MediaSource.prototype.addSourceBuffer
        MediaSource.prototype.addSourceBuffer = function (mimeType: string) {
          installBytePropagationHooks()
          const sourceBuffer = addSourceBuffer.call(this, mimeType)
          sourceBufferOwners.set(sourceBuffer, this)
          return sourceBuffer
        }
        const appendBuffer = SourceBuffer.prototype.appendBuffer
        SourceBuffer.prototype.appendBuffer = function (data: BufferSource) {
          try {
            const source = mseBufferSources.get(data as object) || bufferSources.get(data as object)
              || (ArrayBuffer.isView(data)
                ? mseBufferSources.get(data.buffer) || bufferSources.get(data.buffer)
                : '')
            const owner = sourceBufferOwners.get(this)
            const blobUrl = owner ? mediaSourceBlobs.get(owner) || '' : ''
            if (source && blobUrl) reportMse(blobUrl, source, 'mse')
          } catch {
            // Preserve the page's original append behavior on every observer
            // failure; the extension may miss evidence but cannot break video.
          }
          return appendBuffer.call(this, data)
        }
      } catch {
        // Frozen browser/page prototypes disable this optional correlation
        // layer; fetch/XHR/media detection above remains fully functional.
      }
    }
  },
})
