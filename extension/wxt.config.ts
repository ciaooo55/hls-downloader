import { readFileSync } from 'node:fs'
import { defineConfig } from 'wxt'
import { CHROMIUM_PUBLIC_KEY, FIREFOX_EXTENSION_ID } from './lib/storeIdentity'

// package.json is the single source of the extension version; the environment
// variable stays available as a local release override.
const { version: packageVersion } = JSON.parse(
  readFileSync(new URL('./package.json', import.meta.url), 'utf8'),
) as { version?: string }
const extensionVersion = process.env.HLS_EXTENSION_VERSION || String(packageVersion || '')
if (!extensionVersion) throw new Error('扩展版本缺失：package.json 未提供 version 字段')

export default defineConfig({
  manifestVersion: 3,
  manifest: ({ browser }) => ({
    name: `HLS Downloader 浏览器接管 v${extensionVersion}`,
    description: '嗅探媒体、接管普通下载并发送到 HLS Downloader 桌面端。',
    version: extensionVersion,
    icons: {
      16: 'icon-16.png',
      32: 'icon-32.png',
      48: 'icon-48.png',
      128: 'icon-128.png',
    },
    key: browser === 'chrome' ? CHROMIUM_PUBLIC_KEY : undefined,
    permissions: [
      'downloads', 'contextMenus', 'nativeMessaging', 'storage', 'cookies', 'webRequest', 'alarms',
      ...(browser === 'firefox' ? ['webRequestBlocking'] : []),
      ...(browser === 'chrome' ? ['tabCapture', 'offscreen', 'activeTab'] : []),
    ],
    host_permissions: ['<all_urls>'],
    web_accessible_resources: [{
      resources: ['icon-32.png', 'subtitle-pcm.js'],
      matches: ['<all_urls>'],
      ...(browser === 'chrome' ? { use_dynamic_url: true } : {}),
    }],
    action: { default_title: 'HLS Downloader', default_icon: { 16: 'icon-16.png', 32: 'icon-32.png', 48: 'icon-48.png' } },
    commands: {
      'send-current-page': { suggested_key: { default: 'Ctrl+Shift+Y' }, description: '嗅探当前页面' },
    },
    browser_specific_settings: browser === 'firefox' ? {
      gecko: {
        id: FIREFOX_EXTENSION_ID,
        strict_min_version: '142.0',
        // Native Messaging 也属于浏览器外传输，必须声明下载上下文和用户授权的凭据。
        data_collection_permissions: { required: ['browsingActivity', 'websiteContent', 'authenticationInfo'] },
      },
    } : undefined,
  }),
})
