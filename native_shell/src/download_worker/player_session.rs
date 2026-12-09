//! Player session.

use super::*;

#[derive(Clone)]
pub(super) struct PlayerUiState {
    pub(super) active: bool,
    pub(super) mount_token: String,
    pub(super) session_generation: u64,
    pub(super) layout_generation: u64,
    pub(super) title: String,
    pub(super) task_id: String,
    pub(super) status: String,
    pub(super) paused: bool,
    pub(super) speed: f64,
}

impl Default for PlayerUiState {
    fn default() -> Self {
        Self {
            active: false,
            mount_token: String::new(),
            session_generation: 0,
            layout_generation: 0,
            title: String::new(),
            task_id: String::new(),
            status: "STOPPED".into(),
            paused: false,
            speed: 1.0,
        }
    }
}

impl PlayerUiState {
    pub(super) fn release_mount(&mut self) {
        if !self.mount_token.is_empty() {
            if let Ok(server) = shared_local_media() {
                server.unmount(&self.mount_token);
            }
            self.mount_token.clear();
        }
    }
}

pub(super) fn player_ui_state() -> &'static Mutex<PlayerUiState> {
    static STATE: OnceLock<Mutex<PlayerUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PlayerUiState::default()))
}

pub(super) fn emit_player_session(
    coordinator: &CoreCoordinator,
    state: &PlayerUiState,
) -> Result<Vec<EventEnvelope>, String> {
    let metadata = shared_player()
        .map(|player| player.metadata())
        .unwrap_or_default();
    let paused = metadata.paused.unwrap_or(state.paused);
    let active = metadata.session_active.unwrap_or(state.active);
    let status = if !active {
        "STOPPED"
    } else if paused {
        "PAUSED"
    } else if state.status == "PAUSED" {
        "PLAYING"
    } else {
        &state.status
    };
    coordinator.lock()?.emit(CoreEvent::PlayerSession {
        active,
        session_generation: state.session_generation,
        layout_generation: state.layout_generation,
        title: state.title.clone(),
        task_id: state.task_id.clone(),
        status: status.into(),
        paused,
        speed: metadata.speed.unwrap_or(state.speed),
        position_seconds: metadata.position_seconds,
        duration_seconds: metadata.duration_seconds,
        position_available: metadata.position_available,
        audio_tracks: metadata.audio_tracks,
        subtitle_tracks: metadata.subtitle_tracks,
        volume: metadata.volume,
        muted: metadata.muted,
        buffered_end_seconds: metadata.buffered_end_seconds,
        buffering: metadata.buffering,
        tracks: metadata.tracks,
    })
}

pub(super) fn play_task(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let mut current = player_ui_state()
        .lock()
        .map_err(|_| "player session lock")?;
    let _thumbnails = crate::player_thumbnail::cancel_and_wait()?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let server = shared_local_media()?;
    let url = mount_task_url(coordinator, task_id, server)?;
    let mount_token = media_token_from_url(&url).ok_or("播放地址缺少媒体标识")?;
    let title = crate::player::sanitize_title(if spec.title.trim().is_empty() {
        &spec.filename
    } else {
        &spec.title
    });
    if let Err(error) = shared_player()?.play(&url, &title) {
        server.unmount(&mount_token);
        return Err(error);
    }
    current.release_mount();
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    let state = PlayerUiState {
        active: true,
        mount_token,
        session_generation: GENERATION.fetch_add(1, Ordering::SeqCst) + 1,
        layout_generation: 0,
        title,
        task_id: task_id.to_string(),
        status: "PLAYING".into(),
        paused: false,
        speed: 1.0,
    };
    *current = state.clone();
    drop(current);
    emit_player_session(coordinator, &state)
}

pub(super) fn stop_task_player(coordinator: &CoreCoordinator, task_id: &str) -> Result<(), String> {
    let mut state = player_ui_state()
        .lock()
        .map_err(|_| "player session lock")?;
    if state.active && state.task_id == task_id {
        let _thumbnails = crate::player_thumbnail::cancel_and_wait()?;
        shared_player()?.stop();
        state.release_mount();
        *state = PlayerUiState::default();
        emit_player_session(coordinator, &state)?;
    }
    Ok(())
}

pub(super) fn player_control(action: &str) -> Result<(), String> {
    let player = shared_player()?;
    match action {
        "status" => Ok(()),
        "hide" => player.hide_embed(),
        "pause" => player.pause(true),
        "resume" | "play" => player.pause(false),
        "fullscreen" => player.set_fullscreen(true),
        "windowed" => player.set_fullscreen(false),
        "pip" => player.set_pip(true),
        "unpip" => player.set_pip(false),
        "stop" => {
            let _thumbnails = crate::player_thumbnail::cancel_and_wait()?;
            player.stop();
            Ok(())
        }
        "vol_up" => player.adjust_volume(10.0),
        "vol_down" => player.adjust_volume(-10.0),
        "mute" => player.toggle_mute(),
        other if other.starts_with("volume:") => player.set_volume(
            other
                .trim_start_matches("volume:")
                .parse::<f64>()
                .map_err(|_| "音量无效")?,
        ),
        "seek_fwd" => player.seek_relative(10.0),
        "seek_back" => player.seek_relative(-10.0),
        other if other.starts_with("speed:") => {
            let speed = other
                .trim_start_matches("speed:")
                .parse::<f64>()
                .map_err(|_| "倍速无效")?;
            player.set_speed(speed)
        }
        other if other.starts_with("seek_to:") => player.seek_absolute(
            other
                .trim_start_matches("seek_to:")
                .parse::<f64>()
                .map_err(|_| "播放时间无效")?,
        ),
        other if other.starts_with("audio:") => {
            player.set_audio_track(other.trim_start_matches("audio:"))
        }
        other if other.starts_with("subtitle:") => {
            player.set_subtitle_track(other.trim_start_matches("subtitle:"))
        }
        _ => Err(format!("unknown player action {action}")),
    }
}

pub(super) fn player_control_events(
    coordinator: &CoreCoordinator,
    action: &str,
    expected_generation: Option<u64>,
) -> Result<Vec<EventEnvelope>, String> {
    let state = {
        let mut state = player_ui_state()
            .lock()
            .map_err(|_| "player state lock".to_string())?;
        if expected_generation
            .is_some_and(|generation| !state.active || generation != state.session_generation)
        {
            return Err("播放会话已改变，请刷新播放器状态".into());
        }
        player_control(action)?;
        match action {
            "pause" => {
                state.paused = true;
                state.status = "PAUSED".into();
            }
            "resume" | "play" => {
                state.active = true;
                state.paused = false;
                state.status = "PLAYING".into();
            }
            "stop" => {
                state.release_mount();
                state.active = false;
                state.paused = false;
                state.status = "STOPPED".into();
            }
            "fullscreen" => state.status = "FULLSCREEN".into(),
            "windowed" => state.status = "PLAYING".into(),
            "pip" => state.status = "PIP".into(),
            "unpip" => state.status = "PLAYING".into(),
            other if other.starts_with("speed:") => {
                if let Ok(speed) = other.trim_start_matches("speed:").parse::<f64>() {
                    if speed.is_finite() {
                        state.speed = speed.clamp(0.25, 4.0);
                    }
                }
                state.status = if state.paused {
                    "PAUSED".into()
                } else {
                    "PLAYING".into()
                };
            }
            _ => {}
        }
        state.clone()
    };
    emit_player_session(coordinator, &state)
}

pub(super) fn shared_local_media() -> Result<&'static crate::playback::MediaServer, String> {
    static SERVER: OnceLock<crate::playback::MediaServer> = OnceLock::new();
    start_shared_media(&SERVER, crate::playback::MediaServer::start_local)
}

/// 进程内共享的媒体服务：只缓存启动成功的实例；端口绑定等瞬时失败不缓存，下次调用重试。
pub(super) fn start_shared_media(
    cell: &'static OnceLock<crate::playback::MediaServer>,
    start: fn() -> Result<crate::playback::MediaServer, String>,
) -> Result<&'static crate::playback::MediaServer, String> {
    static START: Mutex<()> = Mutex::new(());
    if let Some(server) = cell.get() {
        return Ok(server);
    }
    let _starting = START
        .lock()
        .map_err(|_| "媒体服务启动锁已损坏".to_string())?;
    if let Some(server) = cell.get() {
        return Ok(server);
    }
    let server = start()?;
    Ok(cell.get_or_init(|| server))
}

pub(super) fn shared_player() -> Result<&'static crate::player::Player, String> {
    static PLAYER: std::sync::OnceLock<crate::player::Player> = std::sync::OnceLock::new();
    Ok(PLAYER.get_or_init(crate::player::Player::default))
}
