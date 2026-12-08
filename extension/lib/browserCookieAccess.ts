import { browser } from 'wxt/browser'
import { cookieHeaderForUrl, cookieLookupUrl, cookieMatchesUrl, cookiePartitionKeyForSrcdoc, cookiePartitionSite, cookiePermissionAllows, isCookieHostPermissionError, isSrcdocCookieHostPermissionError, replayCookieIdentity, type ReplayCookie, type SrcdocFrameContext } from './browserCookies'
import { errorText } from './productCopy'

async function srcdocPartitionKeyForFrame(
  tabId: number,
  frameId: number,
  getPartitionKey: (details: { tabId: number, frameId: number }) => Promise<{ partitionKey: { topLevelSite?: string } }>,
): Promise<{ topLevelSite: string, hasCrossSiteAncestor: boolean } | undefined> {
  const context = await browser.tabs.sendMessage(
    tabId,
    { type: 'srcdoc-partition-context' },
    { frameId },
  ).catch(() => undefined) as SrcdocFrameContext | undefined
  if (!context || typeof context.href !== 'string' || typeof context.origin !== 'string'
    || context.href.split(/[?#]/, 1)[0] !== 'about:srcdoc'
    || !Array.isArray(context.ancestorOrigins) || context.ancestorOrigins.some(origin => typeof origin !== 'string')) return undefined

  let topLevel: { partitionKey: { topLevelSite?: string } }
  try {
    topLevel = await getPartitionKey({ tabId, frameId: 0 })
  } catch (error) {
    if (isCookieHostPermissionError(error)) return undefined
    throw error
  }
  return cookiePartitionKeyForSrcdoc(topLevel.partitionKey?.topLevelSite || '', context)
}

type PartitionKey = NonNullable<ReplayCookie['partitionKey']>

async function partitionKeyForFrame(pageUrl: string, tabId: number, frameId: number): Promise<PartitionKey | undefined> {
  const cookieApi = browser.cookies as typeof browser.cookies & {
    getPartitionKey?: (details: { tabId: number, frameId: number }) => Promise<{ partitionKey: PartitionKey }>
  }
  const fallbackSite = cookiePartitionSite(pageUrl)
  const effectiveFrameId = Number.isInteger(frameId) && frameId >= 0 ? frameId : 0
  let partitionKey: PartitionKey | undefined
  if (tabId >= 0 && cookieApi.getPartitionKey) {
    try {
      partitionKey = (await cookieApi.getPartitionKey({ tabId, frameId: effectiveFrameId })).partitionKey
    } catch (error) {
      if (effectiveFrameId > 0 && isSrcdocCookieHostPermissionError(error)) {
        const recovered = await srcdocPartitionKeyForFrame(
          tabId,
          effectiveFrameId,
          details => cookieApi.getPartitionKey!(details),
        )
        if (!recovered) throw new Error('无法确认当前内嵌页面的 Cookie 分区；请在原网页下载或重新打开页面后重试')
        partitionKey = recovered
      } else if (isCookieHostPermissionError(error) || /No frame with id/i.test(errorText(error))) {
        partitionKey = fallbackSite ? { topLevelSite: fallbackSite } : undefined
      } else {
        throw error
      }
    }
  } else if (fallbackSite) {
    partitionKey = { topLevelSite: fallbackSite }
  }
  return partitionKey
}

export async function cookieRecordsFor(authorizedCookieHosts: string[], url: string, pageUrl = '', tabId = -1, frameId = 0, allPaths = false): Promise<ReplayCookie[]> {
  const cookieUrl = cookieLookupUrl(url)
  if (!cookieUrl) return []
  if (!cookiePermissionAllows(cookieUrl, pageUrl, authorizedCookieHosts)) return []
  // 容器和隐私窗口必须使用发起媒体请求的标签页 Cookie store。
  const stores = tabId >= 0 ? await browser.cookies.getAllCookieStores() : []
  const storeId = stores.find(store => store.tabIds.includes(tabId))?.id
  if (tabId >= 0 && !storeId) throw new Error('无法读取当前标签页的 Cookie 存储；请重新打开网页后重试')
  const partitionKey = await partitionKeyForFrame(pageUrl, tabId, frameId)
  const target = new URL(cookieUrl)
  const queries: Array<{ url?: string, domain?: string }> = [{ url: cookieUrl }]
  const isIpLiteral = /^(?:\d{1,3}\.){3}\d{1,3}$/.test(target.hostname) || target.hostname.includes(':')
  if (allPaths) {
    // 清单未播放到的分片/密钥也需要自己的 Path Cookie；只导出目标主机适用的记录。
    queries.push({ domain: target.hostname })
    if (!isIpLiteral) {
      const labels = target.hostname.split('.')
      for (let i = 1; i < labels.length - 1; i += 1) {
        queries.push({ domain: labels.slice(i).join('.') })
      }
    }
  }
  const collected = new Map<string, ReplayCookie>()
  for (const query of queries) {
    const base = { ...query, ...(storeId ? { storeId } : {}) }
    const values = await browser.cookies.getAll(base)
    const partitioned = partitionKey?.topLevelSite
      ? await browser.cookies.getAll({ ...base, partitionKey }) : []
    for (const cookie of [...values.filter(cookie => !cookie.partitionKey?.topLevelSite), ...partitioned]) {
      const record: ReplayCookie = {
        name: cookie.name, value: cookie.value, domain: cookie.domain, path: cookie.path,
        hostOnly: cookie.hostOnly, secure: cookie.secure,
        ...(cookie.expirationDate === undefined ? {} : { expirationDate: cookie.expirationDate }),
        ...(cookie.partitionKey ? { partitionKey: cookie.partitionKey } : {}),
      }
      // 按每条 Cookie 的 Path 构造 URL，仅检查 Domain/Secure/有效期；发送时再匹配实际 Path。
      if (!cookieMatchesUrl(record, allPaths ? target.origin + record.path : cookieUrl)) continue
      collected.set(replayCookieIdentity(record), record)
    }
  }
  const result = [...collected.values()]
  if (result.length > 256 || JSON.stringify(result).length > 128 * 1024) {
    throw new Error('当前站点 Cookie 超出下载上下文限制；请清理本站过期登录数据后重试')
  }
  return result
}

export async function cookiesFor(authorizedCookieHosts: string[], url: string, pageUrl = '', tabId = -1, frameId = 0): Promise<string> {
  return cookieHeaderForUrl(await cookieRecordsFor(authorizedCookieHosts, url, pageUrl, tabId, frameId), url)
}

export async function tabHasCookiesForUrl(url: string, pageUrl = '', tabId = -1, frameId = 0): Promise<boolean> {
  const cookieUrl = cookieLookupUrl(url)
  if (!cookieUrl) return false
  try {
    const stores = tabId >= 0 ? await browser.cookies.getAllCookieStores() : []
    const storeId = stores.find(store => store.tabIds.includes(tabId))?.id
    if (tabId >= 0 && !storeId) return true
    const base = { url: cookieUrl, ...(storeId ? { storeId } : {}) }
    const unpartitioned = await browser.cookies.getAll(base)
    if (unpartitioned.some(cookie => !cookie.partitionKey?.topLevelSite && cookieMatchesUrl(cookie, cookieUrl))) {
      return true
    }
    const partitionKey = await partitionKeyForFrame(pageUrl, tabId, frameId)
    if (!partitionKey?.topLevelSite) return false
    const partitioned = await browser.cookies.getAll({ ...base, partitionKey })
    return partitioned.some(cookie => cookieMatchesUrl(cookie, cookieUrl))
  } catch {
    return true
  }
}
