import { describe, expect, it } from 'vitest'
import { classifyDownload, classifyResource, compactResources, isPlayableMediaName, isUsefulResource, isPlayableMediaResource, mergeResources, suggestedResourceFilename } from './resources'

describe('resource filename bounds', () => {
  it('does not split a surrogate pair at the suggested filename limit', () => {
    const prefix = 'a'.repeat(199)
    const result = suggestedResourceFilename({
      kind: 'media',
      url: 'https://cdn.test/movie.mp4',
      filename: `${prefix}😀.mp4`,
    })

    expect(result).toBe(prefix)
    expect(/[\uD800-\uDBFF]$/.test(result)).toBe(false)
  })

  it('prefers sanitized page title + .mp4 over generic Bilibili .m4s or videoplayback names', () => {
    expect(suggestedResourceFilename({
      kind: 'media',
      url: 'https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/123-1-30080.m4s?deadline=1',
      audioUrl: 'https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/123-1-30280.m4s?deadline=1',
      filename: '100026.m4s',
      title: '【4K】B站演示视频: 第一集',
    })).toBe('【4K】B站演示视频_ 第一集.mp4')

    expect(suggestedResourceFilename({
      kind: 'media',
      url: 'https://rr1.googlevideo.com/videoplayback?mime=video%2Fmp4',
      filename: 'videoplayback',
      title: 'Tech Keynote 2026',
    })).toBe('Tech Keynote 2026.mp4')
  })

  it('classifies playable media vs archives, installers, documents', () => {
    expect(isPlayableMediaResource({ kind: 'hls', url: 'https://cdn.test/master.m3u8' })).toBe(true)
    expect(isPlayableMediaResource({ kind: 'dash', url: 'https://cdn.test/manifest.mpd' })).toBe(true)
    expect(isPlayableMediaResource({ kind: 'media', url: 'https://cdn.test/video.mp4' })).toBe(true)
    expect(isPlayableMediaResource({
      kind: 'media',
      url: 'https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/123-1-30080.m4s',
      audioUrl: 'https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1/2/123-1-30280.m4s',
    })).toBe(false)
    expect(isPlayableMediaResource({ kind: 'file', url: 'https://cdn.test/movie.mkv' })).toBe(true)
    expect(isPlayableMediaResource({ kind: 'file', url: 'https://cdn.test/archive.zip' })).toBe(false)
    expect(isPlayableMediaResource({ kind: 'file', url: 'https://cdn.test/installer.iso' })).toBe(false)
    expect(isPlayableMediaResource({ kind: 'file', url: 'https://cdn.test/manual.pdf' })).toBe(false)
  })
})

describe('后台请求附件', () => {
  it('附件名是视频时仍算可播放媒体，广告附件不算', () => {
    const url = 'https://cdn.example/api/blob?id=1'
    expect(classifyDownload(url, 'application/octet-stream', 'clip.mp4', 'attachment; filename="clip.mp4"')).toBe('file')
    expect(isPlayableMediaName('clip.mp4')).toBe(true)
    expect(isPlayableMediaName('f.txt')).toBe(false)
    expect(isPlayableMediaName('https://googleads.g.doubleclick.net/pagead/id?slf_rd=1')).toBe(false)
  })
})

describe('页面提示音', () => {
  const bridge = {
    id: 'tone', url: 'https://cdn.test/tone.mp3', kind: 'media' as const, pageUrl: 'https://site.test/player',
    tabId: 7, frameId: 1, seenAt: Date.now(), evidence: ['page_response'],
  }
  const headers = { ...bridge, size: 6636, evidence: ['response_headers'] }

  it('跨域资源计时缺少 MIME 和大小时，先后到达都能与音频响应头匹配', () => {
    const url = 'https://cdn.test/notify.mp3'
    const timing = { ...bridge, url, kind: classifyResource(url)!, evidence: ['page_observation'] }
    const audio = { ...headers, url, kind: classifyResource(url, 'audio/mpeg')!, mimeType: 'audio/mpeg' }
    const first = mergeResources([], timing, 100, true)
    expect(first).toEqual([timing])
    expect(mergeResources(first, audio, 100, true)).toEqual([])
    const filtered = mergeResources([], audio, 100, true)
    expect(mergeResources(filtered, timing, 100, true)).toEqual([])
    const played = { ...timing, evidence: ['playback_confirmed'] }
    expect(mergeResources(filtered, played, 100, true)).toEqual([played])
  })

  it('响应头与页面消息分次到达，两个顺序都过滤提示音，其他框架与实际播放不受影响', () => {
    const first = mergeResources([], bridge, 100, true)
    expect(first).toHaveLength(1)
    expect(mergeResources(first, headers, 100, true)).toEqual([])
    const filtered = mergeResources([], headers, 100, true)
    expect(mergeResources(filtered, bridge, 100, true)).toEqual([])
    const sibling = { ...bridge, frameId: 2 }
    expect(mergeResources(filtered, sibling, 100, true)).toEqual([sibling])
    expect(compactResources([headers, sibling], 100, true)).toEqual([sibling])
    const preloaded = { ...bridge, evidence: ['current_src'] }
    expect(mergeResources(filtered, preloaded, 100, true)).toEqual([])
    expect(mergeResources([preloaded], headers, 100, true)).toEqual([])
    expect(mergeResources(filtered, { ...bridge, evidence: ['current_src', 'playback_confirmed'] }, 100, true)).toHaveLength(1)
  })

  it('页面采集没有框架编号时也能匹配，切换页面或收到大文件后解除过滤', () => {
    const local = { ...bridge, tabId: undefined, frameId: undefined }
    const filtered = mergeResources([], { ...headers, pageUrl: 'https://site.test/' }, 240, false, local.pageUrl)
    expect(mergeResources(filtered, local)).toEqual([])
    expect(mergeResources(filtered, { ...local, pageUrl: 'https://site.test/next' })).toHaveLength(1)
    expect(mergeResources(filtered, { ...local, size: 1024 * 1024 })).toHaveLength(1)
    expect(mergeResources([], local)).toHaveLength(1)
  })

  it('几 KB 且未被播放的音频不列出，被 <audio> 播放的保留', () => {
    const base = { id: 'a', url: 'https://www.youtube.com/s/search/audio/success.mp3', kind: 'media', mimeType: 'audio/mpeg', size: 6636 } as any
    expect(isUsefulResource({ ...base, evidence: ['response_headers'] })).toBe(false)
    expect(isUsefulResource({ ...base, evidence: ['current_src', 'playback_confirmed'] })).toBe(true)
    expect(isUsefulResource({ ...base, size: 4 * 1024 * 1024, evidence: ['response_headers'] })).toBe(true)
    const bridged = { ...base, size: undefined, evidence: ['page_response'] }
    expect(compactResources([{ ...base, url: 'https://cdn.example/a.m3u8', kind: 'hls', mimeType: 'audio/x-mpegurl', size: 900, evidence: ['response_headers'] }])).toHaveLength(1)
    expect(compactResources([{ ...base, evidence: ['response_headers'] }, bridged])).toEqual([])
    expect(compactResources([{ ...base, evidence: ['response_headers'] }, { ...bridged, evidence: ['current_src', 'playback_confirmed'] }])).toHaveLength(1)
  })
})
