import type { startMainBridge } from './pageBridge'

// Native Messaging accepts 4 MiB including base64 and JSON.
export const MAX_EXPORT_BYTES = 2 * 1024 * 1024
const MAX_CACHED_BYTES = 8 * MAX_EXPORT_BYTES

/** Keep an independent URL alive if the page revokes its link immediately after click(). */
export function observeLocalExports(bridge: ReturnType<typeof startMainBridge>) {
  const objects = new Map<string, Blob>()
  let cachedBytes = 0
  const create = URL.createObjectURL.bind(URL)
  const revoke = URL.revokeObjectURL.bind(URL)
  function forget(url: string) {
    const blob = objects.get(url)
    if (!blob) return
    cachedBytes -= blob.size
    objects.delete(url)
  }
  Reflect.set(URL, 'revokeObjectURL', (url: string) => {
    forget(url)
    revoke(url)
  })
  function remember(url: string, blob: Blob) {
    if (blob.size > MAX_EXPORT_BYTES) return
    // Thumbnails should not evict a document after only a few small previews.
    while (objects.size >= 128 || cachedBytes + blob.size > MAX_CACHED_BYTES) {
      forget(objects.keys().next().value!)
    }
    objects.set(url, blob)
    cachedBytes += blob.size
  }
  function intercept(event: MouseEvent, link: HTMLAnchorElement | HTMLAreaElement) {
    if (!event.cancelable || event.defaultPrevented || event.button !== 0 || event.altKey
      || event.ctrlKey || event.shiftKey || event.metaKey || !link.hasAttribute('download')) return
    const href = link.href
    const blob = objects.get(href.split('#', 1)[0])
    if (!link.isConnected && href.startsWith('blob:') && !blob) {
      // Detached links never reach the isolated window click listener. Keep
      // the original URL for Alt/Insert even when the bytes stay in Firefox.
      bridge.dispatch(window, bridge.events.localExport, { detail: JSON.stringify({ href }) })
      return
    }
    if (!blob && (!href.startsWith('data:') || href.length > Math.ceil(MAX_EXPORT_BYTES / 3) * 4 + 1024)) return
    const source = blob ? create(blob) : href
    const claimed = !bridge.dispatch(window, bridge.events.localExport, {
      cancelable: true, detail: JSON.stringify({ source, href: blob ? href : undefined, filename: link.download }),
    })
    if (claimed) event.preventDefault()
    if (blob) {
      if (claimed) setTimeout(() => revoke(source), 60_000)
      else revoke(source)
    }
  }
  window.addEventListener('click', event => {
    const link = event.composedPath().find(node => node instanceof HTMLAnchorElement || node instanceof HTMLAreaElement)
    if (link) intercept(event, link)
  })
  return { remember, intercept }
}

export async function encodeLocalExport(source: string) {
  const blob = await (await fetch(source)).blob()
  if (blob.size > MAX_EXPORT_BYTES) return null
  const encoded = await new Promise<string>((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(reader.error)
    reader.onload = () => resolve(String(reader.result).split(';base64,').pop()!)
    reader.readAsDataURL(blob)
  })
  return { encoded, size: blob.size, mimeType: blob.type }
}
