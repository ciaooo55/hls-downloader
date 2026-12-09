//! Chromecast.

use super::*;

pub(super) fn chromecast_play(
    endpoint: &str,
    media_url: &str,
    title: &str,
) -> Result<String, String> {
    let (host, port) = endpoint
        .rsplit_once(':')
        .ok_or_else(|| "Chromecast 地址无效".to_string())?;
    let port: u16 = port
        .parse()
        .map_err(|_| "Chromecast 端口无效".to_string())?;
    if !is_lan_host(host) {
        return Err("Chromecast 必须在局域网".into());
    }
    #[cfg(windows)]
    {
        chromecast_play_windows(host, port, media_url, title)
    }
    #[cfg(not(windows))]
    {
        let _ = (port, media_url, title);
        Err("Chromecast 投屏使用 Windows Schannel".into())
    }
}

pub(super) fn chromecast_control(
    endpoint: &str,
    action: &str,
) -> Result<CastPlaybackStatus, String> {
    let (host, port) = endpoint
        .rsplit_once(':')
        .ok_or_else(|| "Chromecast 地址无效".to_string())?;
    let port: u16 = port
        .parse()
        .map_err(|_| "Chromecast 端口无效".to_string())?;
    if !is_lan_host(host) {
        return Err("Chromecast 必须在局域网".into());
    }
    #[cfg(windows)]
    {
        chromecast_control_windows(host, port, action)
    }
    #[cfg(not(windows))]
    {
        let _ = (port, action);
        Err("Chromecast 投屏使用 Windows Schannel".into())
    }
}

#[cfg(windows)]
pub(super) fn chromecast_connect_windows(
    host: &str,
    port: u16,
) -> Result<schannel::tls_stream::TlsStream<TcpStream>, String> {
    let raw = TcpStream::connect_timeout(
        &SocketAddr::from((
            host.parse::<Ipv4Addr>()
                .map_err(|error| error.to_string())?,
            port,
        )),
        Duration::from_secs(4),
    )
    .map_err(|error| error.to_string())?;
    raw.set_write_timeout(Some(Duration::from_secs(4)))
        .map_err(|error| error.to_string())?;
    raw.set_read_timeout(Some(Duration::from_millis(900)))
        .map_err(|error| error.to_string())?;
    let cred = schannel::schannel_cred::SchannelCred::builder()
        .acquire(schannel::schannel_cred::Direction::Outbound)
        .map_err(|error| error.to_string())?;
    // The Chromecast certificate is self-signed, so chain verification can never
    // succeed and the leaf has to be accepted. It must not be accepted blindly:
    // pin the leaf, and refuse an endpoint whose certificate changed. See
    // check_cast_certificate.
    let endpoint = format!("{host}:{port}");
    let database = crate::profile_paths::default_v7_database_path();
    let root = database
        .parent()
        .ok_or("无法定位 Chromecast 证书记录目录")?
        .to_owned();
    schannel::tls_stream::Builder::new()
        .domain(host)
        .verify_callback(move |validation| {
            let fingerprint = cast_certificate_fingerprint(&validation).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Chromecast 未提供可用于固定的 TLS 证书",
                )
            })?;
            remember_cast_tls_pin(&root, &endpoint, &fingerprint)
        })
        .connect(cred, raw)
        .map_err(|e| e.to_string())
}

/// SHA-256 fingerprint of the leaf certificate the server presented, uppercase hex.
#[cfg(windows)]
pub(super) fn cast_certificate_fingerprint(
    validation: &schannel::tls_stream::CertValidationResult,
) -> Option<String> {
    let leaf = validation.chain()?.get(0)?;
    let digest = leaf
        .fingerprint(schannel::cert_context::HashAlgorithm::sha256())
        .ok()?;
    Some(digest.iter().map(|byte| format!("{byte:02X}")).collect())
}

/// Trust-on-first-use TLS pinning for Chromecast connections.
///
/// A Chromecast presents a self-signed certificate, so normal chain verification
/// can never succeed and the leaf has to be accepted. Accepting *every*
/// certificate is not the same thing: an on-path LAN attacker needs no trusted root
/// to impersonate a receiver, and the media URL, transportId and playback status all
/// travel over that channel.
///
/// The leaf certificate is therefore fingerprinted per endpoint. The first
/// connection pins it; a later connection to the same endpoint that presents a
/// different certificate is refused. See `check_cast_certificate`.
pub(super) const CAST_TLS_PIN_FILE: &str = "cast-tls-pins.json";

pub(super) fn read_cast_pins(root: &Path) -> std::io::Result<BTreeMap<String, String>> {
    match std::fs::read(root.join(CAST_TLS_PIN_FILE)) {
        Ok(data) => serde_json::from_slice(&data).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

pub(super) fn remember_cast_tls_pin(
    root: &Path,
    endpoint: &str,
    fingerprint: &str,
) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    // Multiple Core processes may share a profile. Lock a separate file so the
    // pin database can still be atomically replaced while the lock is held.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("cast-tls-pins.lock"))?;
    lock.lock()?;
    let mut pins = read_cast_pins(root)?;
    let existing = pins.get(endpoint).map(String::as_str);
    check_cast_certificate(existing, endpoint, fingerprint)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
    if existing.is_some() {
        return Ok(());
    }
    pins.insert(endpoint.to_string(), fingerprint.to_string());
    let bytes = serde_json::to_vec_pretty(&pins)?;
    let temporary = root.join("cast-tls-pins.tmp");
    let result = std::fs::write(&temporary, bytes).and_then(|()| {
        crate::atomic_replace::replace_file(&temporary, &root.join(CAST_TLS_PIN_FILE))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Decides whether a freshly observed Chromecast certificate may be trusted.
///
/// Kept free of I/O so the decision itself is testable. `pinned` is the previously
/// recorded fingerprint for the endpoint, if any.
pub(super) fn check_cast_certificate(
    pinned: Option<&str>,
    endpoint: &str,
    fingerprint: &str,
) -> Result<(), String> {
    match pinned {
        Some(pinned) if pinned == fingerprint => Ok(()),
        Some(pinned) => Err(format!(
            "Chromecast {endpoint} 的 TLS 证书已变化（已固定 {pinned}，当前 {fingerprint}）。\
             若这是您重新配台的设备，请删除 Core 同目录下的 {CAST_TLS_PIN_FILE} 后重试。"
        )),
        None => Ok(()),
    }
}

pub(super) fn select_chromecast_transport(
    value: &serde_json::Value,
    launch: bool,
) -> Option<String> {
    let apps = value.pointer("/status/applications")?.as_array()?;
    let app_supports_media_ns = |app: &serde_json::Value| {
        app.get("namespaces")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|list| {
                list.iter().any(|item| {
                    item.get("name")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| item.as_str())
                        .is_some_and(|ns| ns == CAST_NS_MEDIA)
                })
            })
    };
    let app_is_default_receiver = |app: &serde_json::Value| {
        app.get("appId")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case(CAST_APP_DEFAULT_MEDIA))
    };
    let app_transport = |app: &serde_json::Value| {
        if app.get("isIdleScreen").and_then(serde_json::Value::as_bool) == Some(true) {
            return None;
        }
        app.get("transportId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    };
    if launch {
        for app in apps {
            if app_is_default_receiver(app)
                && (app_supports_media_ns(app) || app.get("namespaces").is_none())
            {
                if let Some(id) = app_transport(app) {
                    return Some(id);
                }
            }
        }
        return None;
    }
    for app in apps {
        if app_is_default_receiver(app) {
            if let Some(id) = app_transport(app) {
                return Some(id);
            }
        }
    }
    for app in apps {
        if app_supports_media_ns(app) {
            if let Some(id) = app_transport(app) {
                return Some(id);
            }
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn chromecast_transport<W: Read + Write>(
    stream: &mut W,
    launch: bool,
) -> Result<String, String> {
    write_cast(
        stream,
        CAST_NS_CONNECTION,
        "receiver-0",
        r#"{"type":"CONNECT"}"#,
    )?;
    write_cast(
        stream,
        CAST_NS_RECEIVER,
        "receiver-0",
        r#"{"type":"GET_STATUS","requestId":1}"#,
    )?;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut launched = false;
    while Instant::now() < deadline {
        let Some((namespace, payload)) = read_cast(stream)? else {
            continue;
        };
        if namespace == CAST_NS_HEARTBEAT && payload.contains("PING") {
            write_cast(
                stream,
                CAST_NS_HEARTBEAT,
                "receiver-0",
                r#"{"type":"PONG"}"#,
            )?;
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        let msg_type = value.get("type").and_then(|item| item.as_str());
        if msg_type == Some("LAUNCH_ERROR") {
            return Err("Chromecast 拒绝启动默认媒体接收器".into());
        }
        if msg_type != Some("RECEIVER_STATUS") {
            continue;
        }
        if let Some(transport) = select_chromecast_transport(&value, launch) {
            return Ok(transport);
        }
        if !launch {
            return Err("Chromecast 当前没有活动的媒体会话".into());
        }
        if !launched {
            launched = true;
            let body = serde_json::json!({
                "type": "LAUNCH",
                "appId": CAST_APP_DEFAULT_MEDIA,
                "requestId": 2
            })
            .to_string();
            write_cast(stream, CAST_NS_RECEIVER, "receiver-0", &body)?;
        }
    }
    Err("Chromecast 没有返回会话".into())
}

pub(super) fn chromecast_status_from_value(
    label: &str,
    value: &serde_json::Value,
) -> Option<CastPlaybackStatus> {
    let status = value.pointer("/status/0")?;
    let state = status
        .get("playerState")
        .and_then(|item| item.as_str())
        .unwrap_or("UNKNOWN")
        .to_ascii_uppercase();
    let position = status
        .get("currentTime")
        .and_then(|item| item.as_f64())
        .unwrap_or(0.0)
        .max(0.0) as u64;
    let duration = status
        .pointer("/media/duration")
        .and_then(|item| item.as_f64())
        .unwrap_or(0.0)
        .max(0.0) as u64;
    Some(CastPlaybackStatus {
        label: label.to_string(),
        device_kind: "chromecast".into(),
        supported_actions: [
            "status",
            "play",
            "pause",
            "seek_back",
            "seek_forward",
            "seek_to",
            "stop",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        playing: matches!(state.as_str(), "PLAYING" | "BUFFERING"),
        paused: state == "PAUSED",
        position_seconds: position,
        duration_seconds: duration,
        position_available: true,
        state,
    })
}

#[cfg(windows)]
pub(super) fn chromecast_read_status<W: Read + Write>(
    stream: &mut W,
    transport: &str,
    label: &str,
) -> Result<(CastPlaybackStatus, i64), String> {
    write_cast(
        stream,
        CAST_NS_MEDIA,
        transport,
        r#"{"type":"GET_STATUS","requestId":10}"#,
    )?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let Some((namespace, payload)) = read_cast(stream)? else {
            continue;
        };
        if namespace == CAST_NS_HEARTBEAT && payload.contains("PING") {
            write_cast(
                stream,
                CAST_NS_HEARTBEAT,
                "receiver-0",
                r#"{"type":"PONG"}"#,
            )?;
            continue;
        }
        if namespace != CAST_NS_MEDIA {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        if value.get("type").and_then(|item| item.as_str()) != Some("MEDIA_STATUS") {
            continue;
        }
        if let Some(status) = chromecast_status_from_value(label, &value) {
            let session_id = value
                .pointer("/status/0/mediaSessionId")
                .and_then(|item| item.as_i64())
                .unwrap_or(0);
            return Ok((status, session_id));
        }
    }
    Err("Chromecast 没有返回播放状态".into())
}

#[cfg(windows)]
pub(super) fn chromecast_control_windows(
    host: &str,
    port: u16,
    action: &str,
) -> Result<CastPlaybackStatus, String> {
    let mut stream = chromecast_connect_windows(host, port)?;
    let transport = chromecast_transport(&mut stream, false)?;
    write_cast(
        &mut stream,
        CAST_NS_CONNECTION,
        &transport,
        r#"{"type":"CONNECT"}"#,
    )?;
    let label = last_device_label();
    let (mut status, session_id) = chromecast_read_status(&mut stream, &transport, &label)?;
    let (operation, seconds) = parse_control_action(action);
    if operation == "status" {
        return Ok(status);
    }
    if !matches!(operation, "play" | "pause" | "stop" | "seek" | "seek_to") {
        return Err(format!("不支持的投屏控制操作: {operation}"));
    }
    let mut body = serde_json::json!({
        "type": operation.to_ascii_uppercase(),
        "requestId": 11,
        "mediaSessionId": session_id,
    });
    if operation == "seek" || operation == "seek_to" {
        let current = if operation == "seek" {
            status.position_seconds as i64
        } else {
            0
        };
        body["type"] = serde_json::Value::String("SEEK".into());
        body["currentTime"] = serde_json::json!((if operation == "seek" {
            current.saturating_add(seconds)
        } else {
            seconds
        })
        .max(0));
        body["resumeState"] = serde_json::Value::String("PLAYBACK_UNCHANGED".into());
    }
    write_cast(&mut stream, CAST_NS_MEDIA, &transport, &body.to_string())?;
    if operation == "stop" {
        status.playing = false;
        status.paused = false;
        status.position_seconds = 0;
        status.state = "STOPPED".into();
        return Ok(status);
    }
    chromecast_read_status(&mut stream, &transport, &label)
        .map(|(status, _)| status)
        .or_else(|_| {
            status.playing =
                operation == "play" || (operation.starts_with("seek") && status.playing);
            status.paused = operation == "pause";
            Ok(status)
        })
}

#[cfg(windows)]
pub(super) fn chromecast_play_windows(
    host: &str,
    port: u16,
    media_url: &str,
    title: &str,
) -> Result<String, String> {
    let mut stream = chromecast_connect_windows(host, port)?;
    let transport = chromecast_transport(&mut stream, true)?;
    write_cast(
        &mut stream,
        CAST_NS_CONNECTION,
        &transport,
        r#"{"type":"CONNECT"}"#,
    )?;
    let mime = chromecast_mime(media_url, title);
    let stream_type = if mime.contains("mpegurl") || mime.contains("dash") {
        "LIVE"
    } else {
        "BUFFERED"
    };
    let load = serde_json::json!({
        "type": "LOAD",
        "requestId": 3,
        "autoplay": true,
        "currentTime": 0,
        "media": {
            "contentId": media_url,
            "streamType": stream_type,
            "contentType": mime,
            "metadata": {
                "metadataType": 0,
                "title": title
            }
        }
    })
    .to_string();
    write_cast(&mut stream, CAST_NS_MEDIA, &transport, &load)?;
    Ok(host.to_string())
}

pub(super) fn chromecast_mime(media_url: &str, title: &str) -> &'static str {
    let leaf = format!("{title} {media_url}").to_ascii_lowercase();
    if leaf.contains(".m3u8") || leaf.contains("mpegurl") {
        "application/vnd.apple.mpegurl"
    } else if leaf.contains(".mpd") {
        "application/dash+xml"
    } else if leaf.contains(".webm") {
        "video/webm"
    } else if leaf.contains(".mkv") {
        "video/x-matroska"
    } else if leaf.contains(".mp3") {
        "audio/mpeg"
    } else if leaf.contains(".m4a") {
        "audio/mp4"
    } else if leaf.contains(".aac") {
        "audio/aac"
    } else {
        "video/mp4"
    }
}

pub(super) fn write_cast<W: Write>(
    stream: &mut W,
    namespace: &str,
    destination: &str,
    payload: &str,
) -> Result<(), String> {
    stream
        .write_all(&encode_cast_message(namespace, destination, payload))
        .map_err(|error| error.to_string())
}

pub(super) fn read_cast<R: Read>(stream: &mut R) -> Result<Option<(String, String)>, String> {
    let mut header = [0u8; 4];
    if let Err(error) = stream.read_exact(&mut header) {
        return match error.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Ok(None),
            _ => Err(format!("Chromecast 连接已断开: {error}")),
        };
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > 64 * 1024 {
        return Err("Chromecast 帧过长".into());
    }
    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .map_err(|error| error.to_string())?;
    let mut frame = header.to_vec();
    frame.extend(body);
    Ok(decode_cast_payload(&frame))
}
