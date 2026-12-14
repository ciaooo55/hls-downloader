import type { MediaResource } from './resources'

export const SPLIT_AUDIO_PUSH_ERROR = '该视频为音画分离流，请先点击下载合并后再投屏播放'

export function resolveMediaPushResource<T extends Pick<MediaResource, 'url' | 'manifestUrl'>>(
  resource: T,
): T {
  const manifestUrl = resource.manifestUrl?.trim()
  if (manifestUrl && /^https?:\/\//i.test(manifestUrl)) {
    return { ...resource, url: manifestUrl }
  }
  return resource
}

export function mediaPushRequestId(response: any, label: string): string {
  if (!response?.ok) throw new Error(response?.error || `${label}失败`)
  const status = String(response?.status || '')
  if (status === 'failed' || status === 'canceled') {
    throw new Error(String(response?.message || `${label}未完成`))
  }
  const id = typeof response.id === 'string' ? response.id.trim() : ''
  if (!id) throw new Error(`桌面端没有返回${label}请求 ID`)
  return id
}

export function mediaPushTerminalResult(response: any): any | null {
  if (response?.ok === false) {
    return {
      status: 'failed',
      message: String(response.error || '读取桌面端推送状态失败'),
    }
  }
  const status = String(response?.status || '')
  return ['done', 'failed', 'canceled'].includes(status) ? response : null
}

export type MediaPushKind = 'tvbox' | 'cast'

/** 两种推送只在文案和消息类型上不同；流程由调用方共用。 */
export const MEDIA_PUSH_COPY: Record<MediaPushKind, {
  messageType: 'push-to-tv' | 'cast-to-device'
  label: string
  awaiting: string
  requestFailed: string
  unfinished: string
  done: string
}> = {
  tvbox: {
    messageType: 'push-to-tv',
    label: 'TVBox 推送',
    awaiting: '请在桌面下载器选择 TVBox 设备',
    requestFailed: '电视推送失败',
    unfinished: '电视推送未完成',
    done: 'TVBox 推送成功',
  },
  cast: {
    messageType: 'cast-to-device',
    label: '投屏',
    awaiting: '请在桌面下载器选择投屏设备',
    requestFailed: '投屏请求失败',
    unfinished: '投屏未完成',
    done: '投屏成功',
  },
}

/** 每秒查询一次桌面端的设备选择结果，直到终态或超时。 */
export async function waitForMediaPushResult(
  queryStatus: () => Promise<unknown>,
  timeoutMs = 130_000,
  intervalMs = 1_000,
): Promise<{ status: string, message?: string }> {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, intervalMs))
    const terminal = mediaPushTerminalResult(await queryStatus().catch(() => null))
    if (terminal) return terminal
  }
  return { status: 'pending', message: '桌面端尚未完成设备选择' }
}
