//! Session.

use super::*;

#[derive(Default)]
pub(super) struct CastSessionState {
    pub(super) device: Option<CastDeviceInfo>,
    pub(super) generation: u64,
}

pub(super) fn last_cast() -> &'static Mutex<CastSessionState> {
    static LAST: OnceLock<Mutex<CastSessionState>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(CastSessionState::default()))
}

pub(crate) fn session_generation() -> u64 {
    last_cast().lock().map_or(0, |state| state.generation)
}

pub(super) fn remember_last_device(device: CastDeviceInfo) {
    if let Ok(mut guard) = last_cast().lock() {
        guard.generation = guard.generation.saturating_add(1);
        guard.device = Some(device);
    }
}

pub fn last_device_label() -> String {
    last_cast()
        .lock()
        .ok()
        .and_then(|guard| guard.device.as_ref().map(|item| item.label.clone()))
        .unwrap_or_default()
}

pub fn remember_tvbox(endpoint: &str) {
    remember_last_device(CastDeviceInfo {
        id: "tvbox:configured".into(),
        label: format!("TVBox · {}", endpoint.trim()),
        location: endpoint.trim().to_string(),
        control_url: endpoint.trim().to_string(),
        service_type: "tvbox".into(),
    });
}

pub fn remember_lan_share(label: &str) {
    remember_last_device(CastDeviceInfo {
        id: "lan:published".into(),
        label: label.to_string(),
        location: String::new(),
        control_url: String::new(),
        service_type: "lan".into(),
    });
}

pub fn last_session_status() -> CastPlaybackStatus {
    let device = last_cast()
        .lock()
        .ok()
        .and_then(|guard| guard.device.clone());
    device
        .as_ref()
        .map(|item| CastPlaybackStatus {
            label: item.label.clone(),
            device_kind: device_kind(item).to_string(),
            supported_actions: supported_actions(item),
            playing: !matches!(device_kind(item), "tvbox" | "lan"),
            state: if matches!(device_kind(item), "tvbox" | "lan") {
                "PUBLISHED"
            } else {
                "PLAYING"
            }
            .into(),
            ..Default::default()
        })
        .unwrap_or_default()
}

pub fn control_session(action: &str) -> Result<CastPlaybackStatus, String> {
    let session = last_cast().lock().ok().and_then(|guard| {
        guard
            .device
            .clone()
            .map(|device| (device, guard.generation))
    });
    let Some((device, generation)) = session else {
        // An idle status read is normal during UI startup and reconnection.
        return if action == "status" {
            Ok(CastPlaybackStatus {
                state: "STOPPED".into(),
                ..Default::default()
            })
        } else {
            Err("当前没有投屏会话".into())
        };
    };
    let kind = device_kind(&device);
    if kind == "tvbox" || kind == "lan" {
        if action != "stop" && action != "status" {
            return Err(if kind == "tvbox" {
                "TVBox 没有统一的远程播放控制协议，请在电视端操作"
            } else {
                "局域网播放地址不提供远程播放控制"
            }
            .into());
        }
        if action == "stop" {
            clear_last_device(generation);
        }
        return Ok(CastPlaybackStatus {
            label: device.label,
            device_kind: kind.into(),
            state: if action == "stop" {
                "STOPPED"
            } else {
                "PUBLISHED"
            }
            .into(),
            ..Default::default()
        });
    }
    let result = if kind == "chromecast" {
        chromecast_control(&device.control_url, action)
    } else {
        dlna_control(&device, action)
    };
    if action == "stop" {
        clear_last_device(generation);
        return Ok(match result {
            Ok(mut status) => {
                status.playing = false;
                status.paused = false;
                status.state = "STOPPED".into();
                status
            }
            Err(_) => CastPlaybackStatus {
                label: device.label.clone(),
                device_kind: kind.into(),
                supported_actions: supported_actions(&device),
                playing: false,
                paused: false,
                position_seconds: 0,
                duration_seconds: 0,
                position_available: false,
                state: "STOPPED".into(),
            },
        });
    }
    result
}

pub(super) fn clear_last_device(generation: u64) {
    if let Ok(mut guard) = last_cast().lock() {
        if guard.generation == generation {
            guard.device = None;
        }
    }
}

pub(super) fn device_kind(device: &CastDeviceInfo) -> &'static str {
    if device.service_type == "lan" || device.id.starts_with("lan:") {
        "lan"
    } else if device.service_type == "tvbox" || device.id.starts_with("tvbox:") {
        "tvbox"
    } else if device.service_type == "chromecast" || device.id.starts_with("chromecast:") {
        "chromecast"
    } else {
        "dlna"
    }
}

pub(super) fn supported_actions(device: &CastDeviceInfo) -> Vec<String> {
    if matches!(device_kind(device), "tvbox" | "lan") {
        vec!["stop".into()]
    } else {
        [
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
        .collect()
    }
}

pub(super) fn parse_control_action(action: &str) -> (&str, i64) {
    if let Some(value) = action.strip_prefix("seek_to:") {
        return ("seek_to", value.parse().unwrap_or(0));
    }
    if let Some(value) = action.strip_prefix("seek:") {
        return ("seek", value.parse().unwrap_or(0));
    }
    match action {
        "seek_back" => ("seek", -10),
        "seek_forward" => ("seek", 10),
        other => (other, 0),
    }
}

pub(super) fn format_duration(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

pub(super) fn parse_duration(value: &str) -> Option<u64> {
    let value = value.trim().split('.').next()?;
    let parts: Vec<_> = value.split(':').collect();
    let (hours, minutes, seconds): (u64, u64, u64) = match parts.as_slice() {
        [minutes, seconds] => (0, minutes.parse().ok()?, seconds.parse().ok()?),
        [hours, minutes, seconds] => (
            hours.parse().ok()?,
            minutes.parse().ok()?,
            seconds.parse().ok()?,
        ),
        _ => return None,
    };
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    hours.checked_mul(3600)?.checked_add(minutes * 60 + seconds)
}
