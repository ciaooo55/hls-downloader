import { browser } from 'wxt/browser'
import { captureSubtitleAudio } from './subtitleAudio'
import type { MediaResource } from './resources'
import { subtitlePage, subtitleSettings, visibleSubtitle, type SubtitleCue, type SubtitleSettings } from './subtitleSettings'

export function installSubtitleContent(ctx: { onInvalidated(callback: () => void): void },
  resolveSource: (media: HTMLMediaElement) => MediaResource | undefined): (node: ParentNode) => void {
  const players = new Map<HTMLMediaElement, { id: string; host: HTMLElement; button: HTMLButtonElement; caption: HTMLElement; source: HTMLElement; status: HTMLElement; options: HTMLDetailsElement; back: HTMLButtonElement; next: HTMLButtonElement; earlier: HTMLButtonElement; later: HTMLButtonElement; hold: HTMLButtonElement; starting: boolean; startError: string }>()
  let nextId = 0
  const documentId = [...crypto.getRandomValues(new Uint32Array(4))].map(value => value.toString(16)).join('-')
  let settings: SubtitleSettings = subtitleSettings(null)
  let allowed = false
  let selected: HTMLMediaElement | undefined
  let sessionId = ''
  let status = 'stopped'
  let error = ''
  let epoch = 0
  let stopCapture: (() => void | Promise<void>) | undefined
  let readyEnd = 0
  let preparing = false
  let resumeAfterPrepare = false
  let resumePending = false
  let sourceId = ''
  let audioTrackId = ''
  const trackIdentity = (media: HTMLMediaElement) => JSON.stringify(Array.from(((media as any).audioTracks || []) as ArrayLike<{ enabled: boolean; language: string; label: string }>)
    .filter(track => track.enabled).map(track => [track.language, track.label]))
  let capture = ''
  let note = ''
  const cues = new Map<string, SubtitleCue>()
  let live: { cue: SubtitleCue; at: number; position: number } | undefined
  let sourceUrl = ''
  let cueLanguages = ''
  let pageUrl = ''
  let invalidated = false
  let reporting = false
  let inventoryQueued = false
  let forceNextReport = false
  let hadReportedPlayers = false
  let inventoryTimer: ReturnType<typeof setTimeout> | undefined
  let clockTimer: ReturnType<typeof setInterval> | undefined
  const send = (message: Record<string, unknown>) => browser.runtime.sendMessage(message)
  const button = (text: string, click: () => void) => {
    const node = document.createElement('button'); node.textContent = text; node.type = 'button'
    node.addEventListener('click', event => { event.stopPropagation(); if (event.isTrusted) click() }); return node
  }
  const clock = () => {
    if (selected && sessionId && !['stopped', 'failed'].includes(status)) void send({
      type: 'subtitle-clock', sessionId, position: selected.currentTime, rate: selected.playbackRate,
      playing: !selected.paused && !selected.ended && !selected.seeking && selected.readyState >= 2, epoch,
    }).catch(() => undefined)
  }
  const reset = () => { if (selected && sessionId && !['stopping', 'stopped', 'failed'].includes(status)) {
    epoch++; live = undefined; readyEnd = selected.currentTime
    if (capture === 'prefetch') {
      preparing = true; resumeAfterPrepare = resumeAfterPrepare || !selected.paused; selected.pause()
    }
    clock()
  } }
  const rateChanged = () => { clock(); render() }
  const pauseForBuffer = () => {
    if (!selected || selected.paused) return
    preparing = true; resumeAfterPrepare = true; selected.pause()
  }
  const releaseStopCapture = () => {
    const cleanup = stopCapture; stopCapture = undefined
    void Promise.resolve(cleanup?.()).catch(() => undefined)
  }
  const detachSelectedListeners = () => {
    if (!selected) return
    selected.removeEventListener('seeking', reset)
    selected.removeEventListener('ratechange', rateChanged)
  }
  const pick = (media: HTMLMediaElement, id: string) => {
    detachSelectedListeners()
    releaseStopCapture(); capture = ''; note = ''; preparing = false; resumeAfterPrepare = false
    const languages = `${settings.source}:${settings.target}`
    if (selected !== media || sourceUrl !== media.currentSrc || cueLanguages !== languages) cues.clear()
    cueLanguages = languages
    selected = media; sourceUrl = media.currentSrc; sessionId = id; epoch = 0; status = 'connecting'; error = ''; live = undefined
    readyEnd = media.currentTime; sourceId = resolveSource(media)?.id || ''
    audioTrackId = trackIdentity(media)
    selected.addEventListener('seeking', reset); selected.addEventListener('ratechange', rateChanged)
    if (!clockTimer) clockTimer = setInterval(() => { clock(); render() }, 250)
    clock(); render()
  }
  const updatePolicy = async () => {
    const response = await send({ type: 'subtitle-policy-get' }).catch(() => null)
    if (!response?.ok || invalidated) return
    settings = subtitleSettings(response.settings); allowed = response.allowed === true
    if (cueLanguages && cueLanguages !== `${settings.source}:${settings.target}`) { cues.clear(); live = undefined }
    render()
  }
  const seekCue = (media: HTMLMediaElement, direction: -1 | 1) => {
    const ordered = [...cues.values()].filter(cue => cue.final && cue.translation).sort((a, b) => a.start - b.start)
    const next = direction > 0 ? ordered.find(cue => cue.start + settings.offset > media.currentTime + 0.5)
      : ordered.reverse().find(cue => cue.start + settings.offset < media.currentTime - 0.5)
    // 浏览器会截断 currentTime 精度，精确落在语句起点可能被舍入到起点之前。
    if (next) media.currentTime = Math.max(0, next.start + settings.offset + .01)
  }
  const add = (media: HTMLMediaElement) => {
    if (players.has(media)) return
    const id = `media-${documentId}-${++nextId}`
    const host = document.createElement('div'); host.dataset.hlsSubtitle = id
    host.style.display = 'none'
    const shadow = host.attachShadow({ mode: 'open' })
    const style = document.createElement('style')
    // 播放器顶行留给下载和更多操作；窄播放器也不能让字幕工具栏遮住它们。
    style.textContent = `:host{position:fixed;z-index:2147483646;pointer-events:none;display:block;box-sizing:border-box}
      *{box-sizing:border-box} [hidden]{display:none!important}
      .tools{position:absolute;right:10px;top:52px;display:flex;justify-content:flex-end;gap:5px;align-items:center;flex-wrap:wrap;max-width:calc(100% - 20px);pointer-events:auto;font:600 12px "Segoe UI Variable Text","Segoe UI",system-ui;color:#eef1f6;opacity:.86;transition:opacity .16s ease}
      .tools:hover,.tools:focus-within{opacity:1}
      button{border:1px solid rgba(255,255,255,.16);border-radius:999px;padding:5px 11px;background:rgba(16,19,25,.82);backdrop-filter:blur(12px) saturate(150%);color:#f1f4f9;cursor:pointer;font:600 12px/1.2 "Segoe UI Variable Text","Segoe UI",system-ui;box-shadow:0 4px 12px rgba(0,0,0,.36);transition:background-color .14s ease,border-color .14s ease,transform .1s ease}
      button:hover:not(:disabled){background:rgba(36,42,55,.94);border-color:rgba(122,162,255,.55)}
      @media(prefers-reduced-motion:no-preference){button:active:not(:disabled){transform:scale(.96)}}
      button[data-active=true]{background:rgba(46,91,234,.92);border-color:rgba(151,182,255,.68);color:#fff}
      button[data-active=true]:hover:not(:disabled){background:rgba(35,76,212,.96)}
      button:disabled{opacity:.52;cursor:default}
      button:focus-visible,summary:focus-visible{outline:2px solid #97b6ff;outline-offset:2px}
      details{position:relative}
      summary{padding:5px 11px;border:1px solid rgba(255,255,255,.16);border-radius:999px;background:rgba(16,19,25,.82);backdrop-filter:blur(12px) saturate(150%);color:#f1f4f9;cursor:pointer;list-style:none;font:600 12px/1.2 "Segoe UI Variable Text","Segoe UI",system-ui;box-shadow:0 4px 12px rgba(0,0,0,.36);transition:background-color .14s ease,border-color .14s ease}
      summary:hover{background:rgba(36,42,55,.94);border-color:rgba(122,162,255,.55)}
      summary::-webkit-details-marker{display:none}
      .options{position:absolute;right:0;top:34px;width:236px;max-width:calc(100vw - 24px);display:flex;flex-wrap:wrap;gap:6px;padding:9px;border:1px solid rgba(255,255,255,.16);border-radius:12px;background:rgba(16,19,25,.92);backdrop-filter:blur(16px) saturate(160%);box-shadow:0 12px 28px rgba(0,0,0,.55)}
      .options button{border-radius:6px;padding:5px 9px;box-shadow:none}
      .status{padding:4px 10px;border:1px solid rgba(255,255,255,.12);background:rgba(12,14,18,.78);backdrop-filter:blur(10px);border-radius:999px;max-width:190px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-weight:500;font-size:11px;color:#cbd5e1}
      .status:empty{display:none}
      .captions{position:absolute;bottom:48px;left:6%;width:88%;text-align:center;font:600 clamp(15px,2.1vw,25px)/1.42 "Segoe UI Variable Text","Segoe UI","Microsoft YaHei UI",system-ui;color:#f8fafc;text-shadow:0 1px 2px rgba(0,0,0,.9),0 2px 10px rgba(0,0,0,.65);white-space:pre-wrap;overflow-wrap:anywhere;text-wrap:balance}
      .line{display:table;margin:3px auto;padding:4px 13px;border:1px solid rgba(255,255,255,.10);background:rgba(12,14,18,.76);backdrop-filter:blur(10px);border-radius:8px;box-shadow:0 4px 14px rgba(0,0,0,.42)}.line:empty{display:none}
      .source{font-size:.76em;font-weight:450;color:#dbe4f0;padding:2px 10px;background:rgba(12,14,18,.64)}
      @media(prefers-reduced-motion:reduce){*{transition:none!important;animation:none!important}}`
    const tools = document.createElement('div'); tools.className = 'tools'
    const start = button('翻译字幕', () => {
      if (selected === media && !['stopped', 'failed'].includes(status)) {
        const targetSessionId = sessionId
        const resetLocalStop = () => {
          if (invalidated || sessionId !== targetSessionId) return
          status = 'stopped'
          error = ''
          detachSelectedListeners()
          releaseStopCapture()
          preparing = false
          resumeAfterPrepare = false
          live = undefined
          clearInterval(clockTimer)
          clockTimer = undefined
          render()
        }
        void send({ type: 'subtitle-stop', sessionId: targetSessionId }).then(response => {
          if (!response?.ok) resetLocalStop()
        }).catch(() => {
          resetLocalStop()
        })
      } else {
        const ui = players.get(media)
        if (!ui || ui.starting) return
        ui.starting = true; ui.startError = ''; render()
        void send({ type: 'subtitle-start', mediaId: id }).then(response => {
          if (!response?.ok) ui.startError = response?.error || '字幕启动失败'
        }).catch(() => { ui.startError = '插件连接失败，请刷新网页' })
          .finally(() => { ui.starting = false; render() })
      }
    })
    const back = button('上一句', () => seekCue(media, -1)); back.title = '跳到已翻译的上一句'
    const next = button('下一句', () => seekCue(media, 1)); next.title = '跳到已翻译的下一句'
    const offset = (amount: number) => {
      settings.offset = Math.max(-30, Math.min(30, Math.round((settings.offset + amount) * 10) / 10))
      // 页面按钮只临时微调当前页，不修改主程序的默认偏移。
      void send({ type: 'subtitle-offset', offset: settings.offset }).then(updatePolicy).catch(() => undefined)
      render()
    }
    const earlier = button('提前 0.2s', () => offset(-0.2))
    const later = button('延后 0.2s', () => offset(0.2))
    const hold = button('保持暂停', () => { resumeAfterPrepare = false; render() })
    hold.title = '字幕准备完成后保持暂停，由你手动播放'
    const options = document.createElement('details')
    const summary = document.createElement('summary'); summary.textContent = '选项'; summary.setAttribute('aria-label', '字幕选项')
    const extra = document.createElement('div'); extra.className = 'options'
    extra.append(back, next, earlier, later, hold)
    options.append(summary, extra)
    options.addEventListener('click', event => event.stopPropagation())
    options.addEventListener('keydown', event => { if (event.key === 'Escape' && options.open) { options.open = false; summary.focus(); event.stopPropagation() } })
    const state = document.createElement('span'); state.className = 'status'; state.setAttribute('role', 'status')
    tools.append(start, options, state)
    const captions = document.createElement('div'); captions.className = 'captions'; captions.setAttribute('aria-live', 'polite')
    const source = document.createElement('div'); source.className = 'line source'
    const caption = document.createElement('div'); caption.className = 'line translation'
    captions.append(source, caption); shadow.append(style, tools, captions)
    document.documentElement.append(host)
    players.set(media, { id, host, button: start, caption, source, status: state, options, back, next, earlier, later, hold, starting: false, startError: '' })
  }
  const scheduleInventory = () => {
    clearTimeout(inventoryTimer)
    inventoryTimer = undefined
    if (invalidated) return
    const active = Boolean(selected && !['stopped', 'failed'].includes(status))
    if (players.size === 0 && !active) return
    inventoryTimer = setTimeout(() => {
      inventoryTimer = undefined
      void inventory()
    }, active || allowed && players.size > 0 ? 2000 : 10_000)
  }
  const inventory = async (forceReport = false) => {
    if (invalidated) return
    if (reporting) {
      inventoryQueued = true
      if (forceReport) forceNextReport = true
      return
    }
    reporting = true
    try {
      for (const [media, ui] of players) if (!media.isConnected) { ui.host.remove(); players.delete(media) }
      const shouldReport = players.size > 0 || hadReportedPlayers || forceReport || forceNextReport
      forceNextReport = false
      if (shouldReport) {
        const values = [...players].map(([media, ui]) => {
          const rect = media.getBoundingClientRect()
          const audioTracks = (media as any).audioTracks
          const tracks = audioTracks ? Array.from(audioTracks as ArrayLike<{ label: string; language: string }>).map(t => t.label || t.language || '音轨') : []
          return { mediaId: ui.id, label: media.getAttribute('aria-label') || media.title || document.title || '网页播放器',
            playing: !media.paused && !media.ended, area: rect.width * rect.height, tracks }
        })
        hadReportedPlayers = values.length > 0
        const response = await send({ type: 'subtitle-players', players: values })
        if (invalidated) return
        if (response?.ok) {
          settings = subtitleSettings(response.settings); allowed = response.allowed === true
          if (cueLanguages && cueLanguages !== `${settings.source}:${settings.target}`) { cues.clear(); live = undefined }
          const nextPage = subtitlePage(response.pageUrl)
          if (pageUrl && nextPage !== pageUrl) { cues.clear(); live = undefined }
          pageUrl = nextPage
        }
      }
      if (selected && (!selected.isConnected || selected.currentSrc !== sourceUrl)) {
        const media = selected
        const id = sessionId
        const cleanup = stopCapture; stopCapture = undefined
        try { await cleanup?.() } catch {
          void send({ type: 'subtitle-capture-error', sessionId: id, error: '音频尾部未能提交给字幕服务' }).catch(() => undefined)
        }
        void send({ type: 'subtitle-stop', sessionId: id }).catch(() => undefined)
        // 尾音提交期间可能已选择新播放器，旧清理只能释放原会话。
        if (invalidated || sessionId !== id) return
        clearInterval(clockTimer); clockTimer = undefined
        media.removeEventListener('seeking', reset); media.removeEventListener('ratechange', rateChanged)
        selected = undefined; sessionId = ''; cues.clear(); live = undefined
      }
      render()
    } catch {} finally {
      reporting = false
      if (inventoryQueued && !invalidated) {
        const forced = forceNextReport
        inventoryQueued = false
        forceNextReport = false
        void inventory(forced)
      } else {
        scheduleInventory()
      }
    }
  }
  function render() {
    if (invalidated) return
    if (allowed && selected && capture === 'prefetch' && status === 'running') {
      const currentSource = resolveSource(selected)
      if ( currentSource && currentSource.id !== sourceId || trackIdentity(selected) !== audioTrackId || selected.mediaKeys) {
        void send({ type: 'subtitle-capture-error', sessionId, error: '播放器音源已切换，请重新开始翻译' }).catch(() => undefined)
        status = 'failed'; preparing = false; resumeAfterPrepare = false
      } else {
        const ahead = Math.max(0, readyEnd - selected.currentTime)
        const remaining = Math.max(0, selected.duration - selected.currentTime)
        if (!selected.paused && ahead < Math.min(1, remaining) && remaining > .05) pauseForBuffer()
        if (preparing && !selected.seeking && ahead >= Math.min(16, 8 * selected.playbackRate, remaining) - .01 && ahead > 0) {
          preparing = false
          if (resumeAfterPrepare && !resumePending) {
            resumeAfterPrepare = false; resumePending = true
            void selected.play().catch(() => { note = '字幕已准备，请点击播放器播放' }).finally(() => { resumePending = false })
          }
        }
      }
    }
    let canPrevious = false
    let canNext = false
    if (allowed && selected) for (const cue of cues.values()) {
      if (!cue.final || !cue.translation) continue
      if (cue.start + settings.offset < selected.currentTime - .5) canPrevious = true
      if (cue.start + settings.offset > selected.currentTime + .5) canNext = true
      if (canPrevious && canNext) break
    }
    for (const [media, ui] of players) {
      // 关闭字幕即移除整层显示，不能留下禁用按钮遮挡播放器。
      if (!allowed) { ui.host.style.display = 'none'; ui.options.open = false; continue }
      const rect = media.getBoundingClientRect()
      // Firefox 的原生音频文档以 40px VIDEO 呈现，紧凑控件也需要字幕显示空间。
      const visible = rect.width >= 180 && rect.height >= 24 && rect.bottom > 0 && rect.top < innerHeight
      ui.host.style.display = visible ? 'block' : 'none'
      const fullscreen = document.fullscreenElement
      let ancestor: Node = media
      while (ancestor.getRootNode() instanceof ShadowRoot) ancestor = (ancestor.getRootNode() as ShadowRoot).host
      const container = fullscreen && fullscreen.contains(ancestor) && fullscreen !== media ? fullscreen : document.documentElement
      if (ui.host.parentElement !== container) container.append(ui.host)
      ui.host.style.left = `${rect.left}px`; ui.host.style.top = `${rect.top}px`
      ui.host.style.width = `${rect.width}px`; ui.host.style.height = `${Math.max(rect.height, 110)}px`
      const active = selected === media && !['stopped', 'failed'].includes(status)
      ui.options.hidden = !allowed || !active && !(selected === media && cues.size)
      if (ui.options.hidden) ui.options.open = false
      ui.back.hidden = ui.next.hidden = !allowed || !active && !(selected === media && cues.size)
      ui.earlier.hidden = ui.later.hidden = !active
      ui.hold.hidden = !active || selected !== media || !preparing || !resumeAfterPrepare
      ui.status.hidden = !ui.startError && (selected !== media || (!active && !error))
      ui.button.disabled = !allowed || ui.starting
      ui.button.dataset.active = String(active)
      ui.button.textContent = !allowed ? '字幕翻译已关闭' : active ? '停止翻译' : '翻译字幕'
      ui.button.title = !allowed ? '在主程序启用字幕翻译，并检查插件的网页开关' : '在线翻译当前播放器音频'
      ui.status.textContent = ui.startError || (selected !== media ? '' : error || (active ? status === 'running'
        ? `${capture === 'prefetch' ? `${preparing ? '等待字幕' : '同步字幕'} · 已备好 ${Math.max(0, readyEnd - media.currentTime).toFixed(1)} 秒` : media.paused || media.ended ? '等待播放' : '实时翻译'} · ${settings.offset >= 0 ? '+' : ''}${settings.offset.toFixed(1)}s${note ? ` · ${note}` : ''}` : '字幕服务连接中…' : ''))
      ui.status.title = ui.status.textContent || ''
      const cue = allowed && selected === media ? visibleSubtitle(cues.values(), media.currentTime, settings.offset) : undefined
      // 同传有服务端延迟，最新译文在抵达后短暂显示；回看仍严格使用音频时间轴。
      const recent = capture !== 'prefetch' && allowed && active && live && Date.now() >= live.at + Math.max(0, settings.offset * 1000)
        && Date.now() - live.at < 4500 + settings.offset * 1000 && media.currentTime >= live.position - 0.5 ? live.cue : undefined
      const shown = cue || recent
      ui.caption.textContent = shown?.translation || ''
      ui.source.textContent = settings.showSource ? shown?.source || '' : ''
      ui.back.disabled = selected !== media || !canPrevious
      ui.next.disabled = selected !== media || !canNext
    }
  }
  const onPlay = (event: Event) => {
    const media = event.composedPath().find(node => node instanceof HTMLMediaElement) as HTMLMediaElement | undefined
    if (media) { add(media); void inventory() }
  }
  const listener = (message: any, sender: { id?: string }, respond: (value: unknown) => void) => {
    if (sender.id !== browser.runtime.id) return
    if (message?.type === 'subtitle-policy') { void updatePolicy(); return }
    if (message?.type === 'subtitle-inventory') { void inventory(true); return }
    if (message?.type === 'subtitle-select') {
      const media = [...players].find(([, ui]) => ui.id === message.mediaId)?.[0]
      if (!media?.isConnected) { respond({ ok: false, error: '播放器已移除，请重新选择' }); return }
      players.get(media)!.startError = ''
      if (message.settings) settings = subtitleSettings(message.settings)
      pick(media, String(message.sessionId))
      const tracks = Array.from(((media as any).audioTracks || []) as ArrayLike<{ enabled: boolean; label: string; language: string }>)
      const audioIndex = tracks.findIndex(track => track.enabled)
      respond({ ok: true, resourceId: sourceId, position: media.currentTime, duration: media.duration,
        drm: Boolean(media.mediaKeys), audioIndex, audioLabel: tracks[audioIndex]?.label || '', audioLanguage: tracks[audioIndex]?.language || '' })
      return
    }
    if (message?.type === 'subtitle-prefetch-start' && message.sessionId === sessionId && selected) {
      capture = 'prefetch'; preparing = true
      resumeAfterPrepare = !selected.paused
      selected.pause()
      const pausedAt = selected.currentTime
      readyEnd = pausedAt
      const media = selected
      stopCapture = () => {
        if (preparing && resumeAfterPrepare && media.isConnected && media.currentSrc === sourceUrl) {
          void media.play().catch(() => undefined)
        }
        preparing = false; resumeAfterPrepare = false
      }
      clock(); render(); respond({ ok: true, position: pausedAt }); return
    }
    if (message?.type === 'subtitle-capture-start' && message.sessionId === sessionId && selected) {
      const media = selected as HTMLMediaElement & { captureStream?: () => MediaStream; mozCaptureStream?: () => MediaStream }
      const capture = media.captureStream || media.mozCaptureStream
      if (!capture) { respond({ ok: false, error: '当前浏览器不支持播放器音频采集，请使用 Edge 或 Chrome' }); return }
      const id = sessionId
      void (async () => {
        const stream = capture.call(media)
        if (!stream.getAudioTracks().length) { stream.getTracks().forEach(t => t.stop()); throw new Error('播放器未提供可采集音轨，请开始播放或使用 Edge / Chrome') }
        // AudioContext 只读取音频；保持采集流完整，统一在结束时释放各轨道。
        const cleanup = await captureSubtitleAudio(stream, false, (audio, capturedAt, finalFlush) => {
          if (id === sessionId) return send({ type: 'subtitle-audio', sessionId: id, audio, capturedAt, finalFlush }).then(response => {
            if (!response?.ok) throw new Error('音频尾部未能提交给字幕服务')
          })
        })
        // 初始化音频工作线程期间页面可能已卸载，不能再挂接到失效内容脚本。
        if (invalidated || id !== sessionId || ['stopping', 'stopped', 'failed'].includes(status)) {
          await cleanup().catch(() => undefined)
          throw new Error('字幕会话已切换或已结束')
        }
        stopCapture = cleanup
        stream.getAudioTracks()[0]?.addEventListener('ended', () => {
          void send({ type: 'subtitle-capture-ended', sessionId: id }).catch(() => undefined)
        })
      })().then(() => respond({ ok: true })).catch(reason => respond({ ok: false, error: reason instanceof Error ? reason.message : '播放器音频采集失败' }))
      return true
    }
    if (message?.type === 'subtitle-capture-stop' && message.sessionId === sessionId) {
      status = 'stopping'
      const cleanup = stopCapture; stopCapture = undefined
      void Promise.resolve(cleanup?.()).then(() => respond({ ok: true }), () => respond({ ok: false, error: '音频尾部未能提交给字幕服务' }))
      return true
    }
    if (message?.type !== 'subtitle-state' || message.sessionId !== sessionId) return
    const terminal = ['failed', 'stopped'].includes(message.status)
    if (message.epoch !== epoch && !terminal) return
    status = message.status; error = message.error || ''; capture = message.capture || ''; note = message.note || ''
    if (Number.isFinite(message.readyEnd)) readyEnd = Math.max(readyEnd, message.readyEnd)
    if (terminal) {
      detachSelectedListeners()
      releaseStopCapture()
      preparing = false
      resumeAfterPrepare = false
      live = undefined
      clearInterval(clockTimer); clockTimer = undefined
    }
    for (const event of message.events || []) {
      if (event.type !== 'cue' || event.epoch !== epoch || !Number.isFinite(event.start) || !Number.isFinite(event.end)) continue
      const id = `${sessionId}:${epoch}:${String(event.id)}`
      const cue = cues.get(id) || { id, start: event.start, end: event.end, source: '', translation: '', final: false }
      cue.start = event.start; cue.end = event.end
      if (event.role === 'source') cue.source = String(event.text)
      else { cue.translation = String(event.text); cue.final = event.final === true }
      cues.set(id, cue)
      if (cue.translation && selected) live = { cue, at: Date.now(), position: selected.currentTime }
      if (cues.size > 2000) cues.delete(cues.keys().next().value!)
    }
    render()
  }
  browser.runtime.onMessage.addListener(listener)
  document.addEventListener('play', onPlay, true)
  document.addEventListener('playing', onPlay, true)
  document.addEventListener('loadedmetadata', onPlay, true)
  document.addEventListener('fullscreenchange', render)
  window.addEventListener('scroll', render, { passive: true })
  window.addEventListener('resize', render)
  document.querySelectorAll<HTMLMediaElement>('video,audio').forEach(add)
  if (players.size > 0) void inventory()
  ctx.onInvalidated(() => {
    invalidated = true; clearTimeout(inventoryTimer); clearInterval(clockTimer)
    releaseStopCapture(); browser.runtime.onMessage.removeListener(listener)
    detachSelectedListeners()
    document.removeEventListener('play', onPlay, true); document.removeEventListener('playing', onPlay, true)
    document.removeEventListener('loadedmetadata', onPlay, true)
    document.removeEventListener('fullscreenchange', render); window.removeEventListener('scroll', render); window.removeEventListener('resize', render)
    for (const ui of players.values()) ui.host.remove()
  })
  // 与下载入口共用开放 Shadow DOM 的发现与动态节点观察，不再重复遍历整页。
  return node => {
    if (invalidated) return
    const count = players.size
    if (node instanceof HTMLMediaElement) add(node)
    node.querySelectorAll<HTMLMediaElement>('video,audio').forEach(add)
    if (players.size !== count) void inventory()
  }
}
