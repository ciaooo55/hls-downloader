//! Cast session.

use super::*;

#[derive(Clone, Default)]
pub(super) struct CastMount {
    pub(super) token: String,
    pub(super) media_url: String,
    pub(super) title: String,
    pub(super) task_id: String,
}

pub(super) fn active_cast_mount() -> &'static Mutex<Option<CastMount>> {
    static MOUNT: OnceLock<Mutex<Option<CastMount>>> = OnceLock::new();
    MOUNT.get_or_init(|| Mutex::new(None))
}

pub(super) fn remember_cast_mount(
    coordinator: &CoreCoordinator,
    token: &str,
    media_url: &str,
    title: &str,
    task_id: &str,
) {
    let previous = active_cast_mount().lock().ok().and_then(|mut current| {
        current.replace(CastMount {
            token: token.into(),
            media_url: media_url.into(),
            title: title.into(),
            task_id: task_id.into(),
        })
    });
    if let Some(previous) = previous.filter(|item| item.token != token) {
        release_cast_media_mount(coordinator, &previous.token, &previous.task_id);
    }
}

pub(super) fn clear_cast_mount(coordinator: &CoreCoordinator) {
    let mount = active_cast_mount()
        .lock()
        .ok()
        .and_then(|mut current| current.take());
    if let Some(mount) = mount {
        release_cast_media_mount(coordinator, &mount.token, &mount.task_id);
    }
}

pub(super) fn cast_uses_download_cache(root: &Path) -> bool {
    SHARED_CAST_MEDIA
        .get()
        .is_some_and(|server| server.uses_download_cache(root))
}

pub(super) fn release_cast_media_mount(coordinator: &CoreCoordinator, token: &str, task_id: &str) {
    if let Some(server) = SHARED_CAST_MEDIA.get() {
        if let Some(root) = server.release_download_cache(token) {
            cleanup_released_cast_cache(coordinator, task_id, &root);
        }
    }
}

pub(super) fn cleanup_released_cast_cache(
    coordinator: &CoreCoordinator,
    task_id: &str,
    root: &Path,
) {
    let result = (|| -> Result<(), String> {
        let (spec, published, download_subtitles) = {
            let core = coordinator.lock()?;
            if !core
                .snapshot(task_id)
                .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"))
                || keep_temp_files_setting(&core)?
            {
                return Ok(());
            }
            let spec = core.task_spec(task_id).cloned().ok_or("下载任务已不存在")?;
            let paths = TaskPaths::for_task(task_id, &spec)?;
            let published = resolved_task_output(&core, task_id, &paths);
            // 保留成品定位文件，直到实际成品路径也已成功持久化。
            if !core.snapshot(task_id).is_some_and(|task| {
                !task.output_path.is_empty() && Path::new(&task.output_path) == published
            }) {
                return Ok(());
            }
            (
                spec,
                published,
                core.store().setting_bool("download_subtitles", true)?,
            )
        };
        let paths = TaskPaths::for_task(task_id, &spec)?;
        if paths.task_dir() != root {
            return Err("投屏缓存与下载任务不匹配".into());
        }
        if cast_uses_download_cache(&paths.task_dir()) {
            return Ok(());
        }
        {
            let player = player_ui_state()
                .lock()
                .map_err(|_| "player session lock")?;
            if player.active && player.task_id == task_id && !player.mount_token.is_empty() {
                return Ok(());
            }
        }
        let keep_subtitles = download_subtitles
            && publish_subtitle_sidecars(&paths.task_dir(), &published, false).is_err();
        cleanup_completed_media(&paths, &published, keep_subtitles)?;
        if !keep_subtitles {
            cleanup_task_metadata(&paths)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("v7 task {task_id} released cast cache cleanup failed: {error}");
    }
}

pub(super) fn cast_lan_host(device_id: &str) -> Result<String, String> {
    let address = if device_id.trim().is_empty() {
        crate::cast::preferred_lan_ipv4()
    } else {
        crate::cast::device_lan_ipv4(device_id)
    };
    address
        .map(|ip| ip.to_string())
        .ok_or_else(|| "无法确定到投屏设备的局域网出口地址".to_string())
}

pub(super) fn cast_operation() -> &'static Mutex<()> {
    static OPERATION: OnceLock<Mutex<()>> = OnceLock::new();
    OPERATION.get_or_init(|| Mutex::new(()))
}

pub(super) fn cast_control_events(
    coordinator: &CoreCoordinator,
    action: &str,
    generation: Option<u64>,
) -> Result<Vec<EventEnvelope>, String> {
    // Receiver I/O is serialized with source replacement, independently of
    // Core's state lock and of the local-player session.
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    cast_control_events_locked(coordinator, action, generation)
}

pub(super) fn stop_task_cast(coordinator: &CoreCoordinator, task_id: &str) -> Result<(), String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let owns_session = active_cast_mount()
        .lock()
        .map_err(|_| "投屏来源锁不可用")?
        .as_ref()
        .is_some_and(|mount| mount.task_id == task_id);
    if owns_session {
        cast_control_events_locked(coordinator, "stop", None)?;
    }
    Ok(())
}

fn cast_control_events_locked(
    coordinator: &CoreCoordinator,
    action: &str,
    generation: Option<u64>,
) -> Result<Vec<EventEnvelope>, String> {
    let current = crate::cast::session_generation();
    if generation.is_some_and(|expected| expected == 0 || expected != current) {
        return Err("投屏会话已经改变，请刷新后重试".into());
    }
    if action == "stop" {
        let fallback = crate::cast::last_session_status();
        let stop_result = crate::cast::control_session("stop");
        clear_cast_mount(coordinator);
        let playback = match stop_result {
            Ok(playback) => playback,
            Err(_) => crate::cast::CastPlaybackStatus {
                label: fallback.label,
                device_kind: fallback.device_kind,
                state: "STOPPED".into(),
                ..Default::default()
            },
        };
        return coordinator.lock()?.emit(CoreEvent::CastSession {
            active: false,
            session_generation: current,
            title: String::new(),
            device: playback.label,
            status: "STOPPED".into(),
            task_id: String::new(),
            media_url: String::new(),
            device_kind: playback.device_kind,
            supported_actions: Vec::new(),
            playing: false,
            paused: false,
            position_seconds: 0,
            duration_seconds: 0,
            position_available: false,
        });
    }
    let playback = crate::cast::control_session(action)?;
    let mount = active_cast_mount()
        .lock()
        .map_err(|_| "投屏来源锁不可用")?
        .clone()
        .unwrap_or_default();
    coordinator.lock()?.emit(CoreEvent::CastSession {
        active: !playback.device_kind.is_empty(),
        session_generation: current,
        title: mount.title,
        device: playback.label,
        status: match action {
            "pause" => "已暂停投屏".into(),
            "play" => "继续投屏".into(),
            "status" => playback.state.clone(),
            "seek_back" => "已后退 10 秒".into(),
            "seek_forward" => "已快进 10 秒".into(),
            _ if action.starts_with("seek_to:") => "已跳转".into(),
            _ if action.starts_with("seek:") => "已调整播放位置".into(),
            _ => action.into(),
        },
        task_id: mount.task_id,
        media_url: mount.media_url,
        device_kind: playback.device_kind,
        supported_actions: playback.supported_actions,
        playing: playback.playing,
        paused: playback.paused,
        position_seconds: playback.position_seconds,
        duration_seconds: playback.duration_seconds,
        position_available: playback.position_available,
    })
}

pub(super) fn cast_task(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let host = cast_lan_host("")?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let server = shared_media()?;
    let loopback = mount_task_url(coordinator, task_id, server)?;
    let token = media_token_from_url(&loopback).ok_or_else(|| "播放地址无效".to_string())?;
    server.enable_lan();
    let location = match crate::cast::lan_media_url(server, &token, &host) {
        Ok(location) => location,
        Err(error) => {
            release_cast_media_mount(coordinator, &token, task_id);
            return Err(error);
        }
    };
    let title = crate::player::sanitize_title(if spec.title.trim().is_empty() {
        &spec.filename
    } else {
        &spec.title
    });
    let _ = crate::cast::ssdp_notify(&location);
    crate::cast::remember_lan_share("局域网播放地址");
    remember_cast_mount(coordinator, &token, &location, &title, task_id);
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title,
        device: "局域网".into(),
        status: "已在局域网发布播放地址".into(),
        task_id: task_id.to_string(),
        media_url: location,
        device_kind: "lan".into(),
        supported_actions: vec!["stop".into()],
        playing: false,
        paused: false,
        position_seconds: 0,
        duration_seconds: 0,
        position_available: false,
    })
}

pub(super) fn cast_to_device(
    coordinator: &CoreCoordinator,
    task_id: &str,
    device_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let host = cast_lan_host(device_id)?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let server = shared_media()?;
    let loopback = mount_task_url(coordinator, task_id, server)?;
    let token = media_token_from_url(&loopback).ok_or_else(|| "播放地址无效".to_string())?;
    server.enable_lan();
    let location = match crate::cast::lan_media_url(server, &token, &host) {
        Ok(location) => location,
        Err(error) => {
            release_cast_media_mount(coordinator, &token, task_id);
            return Err(error);
        }
    };
    let title = if spec.title.is_empty() {
        spec.filename.clone()
    } else {
        spec.title
    };
    if device_id.trim().is_empty() {
        let _ = crate::cast::ssdp_notify(&location);
        crate::cast::remember_lan_share("局域网播放地址");
        remember_cast_mount(coordinator, &token, &location, &title, task_id);
        return coordinator.lock()?.emit(CoreEvent::CastSession {
            session_generation: crate::cast::session_generation(),
            active: true,
            title,
            device: "局域网".into(),
            status: "已发出局域网投屏通知".into(),
            task_id: task_id.to_string(),
            media_url: location,
            device_kind: "lan".into(),
            supported_actions: vec!["stop".into()],
            playing: false,
            paused: false,
            position_seconds: 0,
            duration_seconds: 0,
            position_available: false,
        });
    }
    let device = match crate::cast::play_on_device(device_id, &location, &title) {
        Ok(device) => device,
        Err(error) => {
            release_cast_media_mount(coordinator, &token, task_id);
            return Err(error);
        }
    };
    let playback = crate::cast::last_session_status();
    remember_cast_mount(coordinator, &token, &location, &title, task_id);
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title,
        device,
        status: "正在投屏".into(),
        task_id: task_id.to_string(),
        media_url: location,
        device_kind: playback.device_kind,
        supported_actions: playback.supported_actions,
        playing: playback.playing,
        paused: playback.paused,
        position_seconds: playback.position_seconds,
        duration_seconds: playback.duration_seconds,
        position_available: playback.position_available,
    })
}

pub(super) fn share_media(
    coordinator: &CoreCoordinator,
    path: &str,
    url: &str,
    title: &str,
    device_id: &str,
    request_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let path = path.trim();
    let url = url.trim();
    if path.is_empty() == url.is_empty() {
        return Err("请选择一个本机媒体文件或媒体链接".into());
    }
    let browser_request = if request_id.is_empty() {
        None
    } else {
        let request = coordinator
            .query_handoffs(Some(request_id), None, false)?
            .into_iter()
            .filter_map(|item| serde_json::from_str::<MediaPushRequest>(&item).ok())
            .find(|item| item.id == request_id && item.status == "pending")
            .ok_or("浏览器投送请求已结束或不存在")?;
        if !path.is_empty() || request.url != url {
            return Err("投送媒体与浏览器请求不匹配".into());
        }
        Some(request)
    };
    let server = shared_media()?;
    server.enable_lan();
    let token = crate::playback::random_mount_token();
    let media_title;
    let media_url = if !path.is_empty() {
        let source = PathBuf::from(path);
        if !source.is_absolute() || !source.is_file() {
            return Err("本机媒体文件不存在".into());
        }
        media_title = if title.trim().is_empty() {
            source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("本机媒体")
                .to_string()
        } else {
            title.trim().to_string()
        };
        let host = cast_lan_host(device_id)?;
        server.mount(&token, source);
        crate::cast::lan_media_url(server, &token, &host)?
    } else {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || url.chars().any(char::is_control)
        {
            return Err("媒体链接必须是有效的 HTTP(S) 地址".into());
        }
        media_title = if title.trim().is_empty() {
            "网页媒体".into()
        } else {
            title.trim().to_string()
        };
        let (spec, explicit_proxy) = coordinator.apply_defaults_to_spec_with_explicit_proxy(
            TaskSpec {
                url: url.to_string(),
                mime_type: browser_request
                    .as_ref()
                    .map(|request| request.mime_type.clone())
                    .unwrap_or_default(),
                credential_ref: browser_request.and_then(|request| request.credential_ref),
                ..TaskSpec::default()
            },
            false,
        )?;
        let (spec, replay) = hydrate_replay_headers(&coordinator.core, spec)?;
        let host = cast_lan_host(device_id)?;
        coordinator.with_explicit_network_policy(&explicit_proxy, || {
            server.mount_proxy(&token, spec, replay)
        })?;
        match crate::cast::lan_media_url(server, &token, &host) {
            Ok(url) => url,
            Err(error) => {
                server.unmount(&token);
                return Err(error);
            }
        }
    };
    if device_id.trim().is_empty() {
        let published_url = media_url.clone();
        let _ = crate::cast::ssdp_notify(&published_url);
        crate::cast::remember_lan_share("局域网播放地址");
        remember_cast_mount(coordinator, &token, &published_url, &media_title, "");
        return coordinator.lock()?.emit(CoreEvent::CastSession {
            session_generation: crate::cast::session_generation(),
            active: true,
            title: media_title,
            device: "局域网".into(),
            status: "已发布局域网播放地址".into(),
            task_id: String::new(),
            media_url: published_url,
            device_kind: "lan".into(),
            supported_actions: vec!["stop".into()],
            playing: false,
            paused: false,
            position_seconds: 0,
            duration_seconds: 0,
            position_available: false,
        });
    }
    let device = match crate::cast::play_on_device(device_id, &media_url, &media_title) {
        Ok(device) => device,
        Err(error) => {
            server.unmount(&token);
            return Err(error);
        }
    };
    let playback = crate::cast::last_session_status();
    remember_cast_mount(coordinator, &token, &media_url, &media_title, "");
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title: media_title,
        device,
        status: if playback.device_kind == "tvbox" {
            "已推送到 TVBox".into()
        } else {
            "正在投屏".into()
        },
        task_id: String::new(),
        media_url,
        device_kind: playback.device_kind,
        supported_actions: playback.supported_actions,
        playing: playback.playing,
        paused: playback.paused,
        position_seconds: playback.position_seconds,
        duration_seconds: playback.duration_seconds,
        position_available: playback.position_available,
    })
}

pub(super) fn push_task_tvbox(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let endpoint = coordinator
        .lock()?
        .store()
        .setting_string("tvbox_endpoint", "")?;
    if endpoint.trim().is_empty() {
        return Err("请先在设置里填写 TVBox 地址".into());
    }
    let host = crate::cast::endpoint_lan_ipv4(&endpoint)
        .map(|ip| ip.to_string())
        .ok_or_else(|| "无法确定到 TVBox 的局域网出口地址".to_string())?;
    let server = shared_media()?;
    let loopback = mount_task_url(coordinator, task_id, server)?;
    let token = media_token_from_url(&loopback).ok_or_else(|| "播放地址无效".to_string())?;
    server.enable_lan();
    let url = match crate::cast::lan_media_url(server, &token, &host) {
        Ok(url) => url,
        Err(error) => {
            release_cast_media_mount(coordinator, &token, task_id);
            return Err(error);
        }
    };
    let title = if spec.title.is_empty() {
        spec.filename
    } else {
        spec.title
    };
    if let Err(error) = crate::cast::push_tvbox(&endpoint, &url, &title) {
        release_cast_media_mount(coordinator, &token, task_id);
        return Err(error);
    }
    crate::cast::remember_tvbox(&endpoint);
    remember_cast_mount(coordinator, &token, &url, &title, task_id);
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title,
        device: format!("TVBox · {endpoint}"),
        status: "已推送到 TVBox".into(),
        task_id: task_id.to_string(),
        media_url: url,
        device_kind: "tvbox".into(),
        supported_actions: vec!["stop".into()],
        playing: false,
        paused: false,
        position_seconds: 0,
        duration_seconds: 0,
        position_available: false,
    })
}

pub(super) fn prepend_configured_tvbox(
    devices: &mut Vec<crate::CastDeviceInfo>,
    configured_endpoint: &str,
) {
    let endpoint = configured_endpoint.trim().trim_end_matches('/').to_string();
    if endpoint.is_empty()
        || devices.iter().any(|device| {
            device.service_type.eq_ignore_ascii_case("tvbox")
                && device
                    .control_url
                    .trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(&endpoint)
        })
    {
        return;
    }
    devices.insert(
        0,
        crate::CastDeviceInfo {
            id: "tvbox:configured".into(),
            label: format!("TVBox · {endpoint}"),
            location: endpoint.clone(),
            control_url: endpoint,
            service_type: "tvbox".into(),
        },
    );
}

pub(super) fn discover_cast(
    coordinator: &CoreCoordinator,
    mode: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let timeout = Duration::from_millis(2500);
    #[cfg(test)]
    let timeout = if std::env::var_os("HLS_V7_CAST_NULL").is_some() {
        Duration::from_millis(1)
    } else {
        timeout
    };
    let normalized_mode = if mode.eq_ignore_ascii_case("tvbox") {
        "tvbox"
    } else if mode.eq_ignore_ascii_case("cast") {
        "cast"
    } else {
        ""
    };
    let mut devices = crate::cast::discover_devices_for_mode(timeout, normalized_mode)?;
    if normalized_mode != "cast" {
        if let Ok(endpoint) = coordinator
            .lock()
            .and_then(|core| core.store().setting_string("tvbox_endpoint", ""))
        {
            prepend_configured_tvbox(&mut devices, &endpoint);
        }
    }
    let message = if devices.is_empty() {
        if normalized_mode == "tvbox" {
            "没有发现 TVBox 接收端，可填写手工地址".to_string()
        } else {
            "没有发现 DLNA / Chromecast，仍可发布局域网播放地址".to_string()
        }
    } else {
        format!(
            "发现 {} 个{}",
            devices.len(),
            if normalized_mode == "tvbox" {
                "TVBox 接收端"
            } else {
                "投屏设备"
            }
        )
    };
    let message = if crate::cast::tun_mode_active() {
        format!("{message}；已识别 TUN 模式并使用物理局域网")
    } else {
        message
    };
    crate::cast::remember_devices(devices.clone());
    let mut core = coordinator.lock()?;
    let mut events = core.emit(CoreEvent::CastDevices { devices })?;
    events.extend(core.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Info,
        message,
    })?);
    Ok(events)
}

pub(super) static SHARED_CAST_MEDIA: OnceLock<crate::playback::MediaServer> = OnceLock::new();

pub(super) fn shared_media() -> Result<&'static crate::playback::MediaServer, String> {
    start_shared_media(&SHARED_CAST_MEDIA, crate::playback::MediaServer::start)
}
