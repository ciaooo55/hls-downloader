use crate::{native_window, MediaPreviewWindow, MediaView, PlayerWindow, WorkbenchWindow};
use base64::Engine;
use hls_client::{
    CoreCommand, CoreEvent, CorePipeRequest, CorePipeResponse, EventEnvelope, PlayerEmbed,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    io::Cursor,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct VideoHost {
    parent: Option<i64>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl VideoHost {
    fn hidden() -> Self {
        Self {
            parent: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }

    #[cfg(windows)]
    fn exposes_parent_pixels(&self, next: &Self) -> bool {
        self.parent.is_some()
            && self.parent == next.parent
            && (next.x > self.x
                || next.y > self.y
                || next.x + next.width < self.x + self.width
                || next.y + next.height < self.y + self.height)
    }
}

pub struct MediaController {
    main: WorkbenchWindow,
    player: RefCell<Option<PlayerWindow>>,
    view: RefCell<MediaView>,
    notice_text: RefCell<slint::SharedString>,
    closing: Cell<bool>,
    resyncing: Cell<bool>,
    pending_stop: Cell<Option<u64>>,
    preview_window: RefCell<Option<MediaPreviewWindow>>,
    active: Cell<bool>,
    session: Cell<u64>,
    layout: Cell<u64>,
    sequence: Cell<u64>,
    task: RefCell<String>,
    audio_ids: RefCell<Vec<String>>,
    subtitle_ids: RefCell<Vec<String>>,
    confirmed_host: RefCell<Option<VideoHost>>,
    pending_embed: RefCell<Option<(u64, u64, VideoHost)>>,
    pending_status: Cell<Option<u64>>,
    pending_thumbnail: Cell<Option<(u64, u64, f64)>>,
    hover_preview: Cell<Option<(f64, Instant)>>,
    shown_preview: Cell<Option<f64>>,
    thumbnail_shown: Cell<bool>,
    next_embed_attempt: Cell<Instant>,
    next_status: Cell<Instant>,
    seek: Cell<Option<f32>>,
    volume: Cell<Option<f32>>,
    request: Rc<dyn Fn(CorePipeRequest) -> bool>,
    id: Rc<dyn Fn() -> u64>,
    thumbnails: RefCell<Option<mpsc::SyncSender<(u64, String, f64)>>>,
    subtitles: RefCell<crate::player_subtitles::PlayerSubtitles>,
    position_updated: Cell<Instant>,
    pending_subtitle_reset: Cell<Option<u64>>,
    pending_controls: RefCell<HashSet<u64>>,
    timer: slint::Timer,
}

impl MediaController {
    pub fn sync_appearance(&self) {
        if let Some(window) = self.player.borrow().as_ref() {
            native_window::inherit_appearance(window, &self.main);
        }
    }

    pub fn keeps_ui_alive(&self) -> bool {
        self.active.get() || self.pending_thumbnail.get().is_some()
    }

    pub fn new(
        main: WorkbenchWindow,
        request: Rc<dyn Fn(CorePipeRequest) -> bool>,
        id: Rc<dyn Fn() -> u64>,
    ) -> Rc<Self> {
        let now = Instant::now();
        let this = Rc::new(Self {
            main,
            player: RefCell::new(None),
            view: RefCell::new(Default::default()),
            notice_text: RefCell::new(Default::default()),
            closing: Cell::new(false),
            resyncing: Cell::new(true),
            pending_stop: Cell::new(None),
            preview_window: RefCell::new(None),
            active: Cell::new(false),
            session: Cell::new(0),
            layout: Cell::new(0),
            sequence: Cell::new(0),
            task: RefCell::new(String::new()),
            audio_ids: RefCell::new(Vec::new()),
            subtitle_ids: RefCell::new(Vec::new()),
            confirmed_host: RefCell::new(None),
            pending_embed: RefCell::new(None),
            pending_status: Cell::new(None),
            pending_thumbnail: Cell::new(None),
            hover_preview: Cell::new(None),
            shown_preview: Cell::new(None),
            thumbnail_shown: Cell::new(false),
            next_embed_attempt: Cell::new(now),
            next_status: Cell::new(now),
            seek: Cell::new(None),
            volume: Cell::new(None),
            request,
            id,
            thumbnails: RefCell::new(None),
            subtitles: RefCell::new(Default::default()),
            position_updated: Cell::new(now),
            pending_subtitle_reset: Cell::new(None),
            pending_controls: RefCell::new(HashSet::new()),
            timer: slint::Timer::default(),
        });
        let weak = Rc::downgrade(&this);
        this.timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(150),
            move || {
                if let Some(this) = weak.upgrade() {
                    this.tick()
                }
            },
        );
        this.status();
        this
    }

    fn command(&self, action: String) -> bool {
        let reset = action.starts_with("seek")
            || action.starts_with("speed:")
            || action.starts_with("audio:");
        let stopping = action == "stop";
        let id = (self.id)();
        let sent = (self.request)(CorePipeRequest::PlayerControl {
            request_id: id,
            session_generation: self.session.get(),
            action,
        });
        if sent {
            self.pending_controls.borrow_mut().insert(id);
            if stopping {
                self.pending_stop.set(Some(id));
            }
        } else {
            self.notice("命令队列已满，请稍后重试");
        }
        if sent && reset {
            self.pending_subtitle_reset.set(Some(id));
            self.subtitles.borrow().suspend();
        }
        sent
    }

    fn status(&self) {
        if self.pending_status.get().is_some() {
            return;
        }
        let id = (self.id)();
        self.next_status
            .set(Instant::now() + Duration::from_millis(600));
        if (self.request)(CorePipeRequest::Command {
            request_id: id,
            command: CoreCommand::PlayerControl {
                action: "status".into(),
            },
        }) {
            self.pending_status.set(Some(id));
        }
    }

    fn notice(&self, text: &str) {
        *self.notice_text.borrow_mut() = text.into();
        if let Some(player) = self.player.borrow().as_ref() {
            player.set_notice(text.into());
        }
    }

    fn action(self: &Rc<Self>, action: &str) {
        if matches!(action, "fullscreen" | "escape" | "stop") {
            self.pending_thumbnail.set(None);
            self.hover_preview.set(None);
            self.shown_preview.set(None);
            self.thumbnail_shown.set(false);
            self.set_thumbnail(slint::Image::default());
        }
        match action {
            "translate" => {
                self.subtitles.borrow_mut().toggle();
            }
            "fullscreen" => {
                if let Some(player) = self.player.borrow().as_ref() {
                    let full = !player.window().is_fullscreen();
                    player.set_fullscreen(full);
                    player.window().set_fullscreen(full);
                }
            }
            "escape" => {
                if let Some(player) = self.player.borrow().as_ref() {
                    player.set_fullscreen(false);
                    player.window().set_fullscreen(false);
                }
            }
            "stop" => {
                if let Some(player) = self.player.borrow().as_ref() {
                    player.set_options_open(false);
                }
                if self.active.get() && self.command("stop".into()) {
                    self.closing.set(true);
                    self.seek.set(None);
                    self.volume.set(None);
                    self.subtitles.borrow().clear_pending_control();
                    if let Some(player) = self.player.borrow().as_ref() {
                        player.set_fullscreen(false);
                        player.window().set_fullscreen(false);
                        let _ = player.hide();
                    }
                }
            }
            value => {
                if self.active.get() {
                    self.subtitles.borrow().user_control(value);
                    self.command(value.into());
                }
            }
        }
    }

    fn show_player(self: &Rc<Self>) {
        if self.player.borrow().is_none() {
            let Ok(player) = PlayerWindow::new() else {
                self.notice("无法创建播放器窗口");
                return;
            };
            let weak = Rc::downgrade(self);
            player.on_action(move |action| {
                if let Some(this) = weak.upgrade() {
                    this.action(&action)
                }
            });
            let weak = Rc::downgrade(self);
            player.on_seek(move |value| {
                if let Some(this) = weak.upgrade() {
                    this.seek.set(Some(value));
                }
            });
            let weak = Rc::downgrade(self);
            player.on_preview(move |value| {
                if let Some(this) = weak.upgrade() {
                    this.hover(value);
                }
            });
            let weak = Rc::downgrade(self);
            player.on_volume(move |value| {
                if let Some(this) = weak.upgrade() {
                    this.volume.set(Some(value));
                }
            });
            let weak = Rc::downgrade(self);
            player.on_audio(move |index| {
                if let Some(this) = weak.upgrade() {
                    this.track(false, index)
                }
            });
            let weak = Rc::downgrade(self);
            player.on_subtitle(move |index| {
                if let Some(this) = weak.upgrade() {
                    this.track(true, index)
                }
            });
            let weak = Rc::downgrade(self);
            player.window().on_close_requested(move || {
                if let Some(this) = weak.upgrade() {
                    this.action("stop");
                }
                slint::CloseRequestResponse::KeepWindowShown
            });
            *self.player.borrow_mut() = Some(player);
        }
        if let Some(player) = self.player.borrow().as_ref() {
            player.set_state(self.view.borrow().clone());
            native_window::inherit_appearance(player, &self.main);
            player.set_notice(self.notice_text.borrow().clone());
            let _ = player.show();
            native_window::prepare_dialog(player, true, true, None);
        }
    }

    fn track(&self, subtitle: bool, index: i32) {
        if !self.active.get() {
            return;
        }
        let ids = if subtitle {
            self.subtitle_ids.borrow()
        } else {
            self.audio_ids.borrow()
        };
        if let Some(id) = usize::try_from(index).ok().and_then(|i| ids.get(i)) {
            self.command(format!(
                "{}:{id}",
                if subtitle { "subtitle" } else { "audio" }
            ));
        }
    }

    fn hover(&self, seconds: f32) {
        if seconds < 0.0 || !seconds.is_finite() {
            self.hover_preview.set(None);
            if self.thumbnail_shown.replace(false) {
                self.shown_preview.set(None);
                self.set_thumbnail(slint::Image::default());
            }
            return;
        }
        // One-second buckets and a short quiet period avoid spawning FFmpeg
        // for every mouse pixel. Late frames only apply to the hovered bucket.
        let seconds = (seconds as f64).floor();
        if self
            .hover_preview
            .get()
            .is_none_or(|(target, _)| target != seconds)
        {
            self.hover_preview
                .set(Some((seconds, Instant::now() + Duration::from_millis(300))));
        }
    }

    fn preview(&self, seconds: f64) {
        if !self.active.get() || self.pending_thumbnail.get().is_some() {
            return;
        }
        // Start the separate, bounded decoder queue only when a preview is requested.
        let mut thumbnails = self.thumbnails.borrow_mut();
        let thumbnails = thumbnails.get_or_insert_with(|| {
            let (sender, jobs) = mpsc::sync_channel::<(u64, String, f64)>(1);
            let weak = self.main.as_weak();
            std::thread::spawn(move || {
                let mut client = hls_client::CachedCoreIpcClient::default();
                while let Ok((request_id, task_id, seconds)) = jobs.recv() {
                    let request = CorePipeRequest::PlayerThumbnail {
                        request_id,
                        task_id,
                        seconds: Some(seconds),
                    };
                    let result = client.request(&request);
                    let response = result.unwrap_or_else(|message| CorePipeResponse::Error {
                        request_id: Some(request_id),
                        code: "thumbnail_connection".into(),
                        message,
                    });
                    if let Ok(json) = serde_json::to_string(&response) {
                        if weak
                            .upgrade_in_event_loop(move |ui| ui.invoke_response_json(json.into()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
            sender
        });
        let id = (self.id)();
        if thumbnails
            .try_send((id, self.task.borrow().clone(), seconds))
            .is_ok()
        {
            self.pending_thumbnail
                .set(Some((id, self.session.get(), seconds)));
        }
    }

    pub fn event(self: &Rc<Self>, envelope: &EventEnvelope) {
        let CoreEvent::PlayerSession {
            active,
            title,
            session_generation,
            layout_generation,
            task_id,
            paused,
            speed,
            position_seconds,
            duration_seconds,
            volume,
            muted,
            buffering,
            tracks,
            ..
        } = &envelope.event
        else {
            return;
        };
        if envelope.sequence != 0 && envelope.sequence <= self.sequence.get() {
            return;
        }
        if envelope.sequence != 0 {
            self.sequence.set(envelope.sequence);
        }
        self.resyncing.set(false);
        let new_session = self.session.replace(*session_generation) != *session_generation;
        if new_session {
            self.closing.set(false);
        }
        if new_session || !active {
            self.pending_stop.set(None);
            self.pending_subtitle_reset.set(None);
            self.pending_controls.borrow_mut().clear();
            self.layout.set(0);
            self.confirmed_host.borrow_mut().take();
            self.pending_embed.borrow_mut().take();
            self.pending_thumbnail.set(None);
            self.set_thumbnail(slint::Image::default());
            self.seek.set(None);
            self.volume.set(None);
            self.hover_preview.set(None);
            self.shown_preview.set(None);
            self.thumbnail_shown.set(false);
        }
        self.layout.set(self.layout.get().max(*layout_generation));
        self.active.set(*active);
        *self.task.borrow_mut() = task_id.clone();
        let previous = self.view.borrow().clone();
        let expected = previous.position as f64
            + if !previous.paused && !previous.buffering {
                self.position_updated.get().elapsed().as_secs_f64() * previous.speed as f64
            } else {
                0.0
            };
        self.position_updated.set(Instant::now());
        self.subtitles
            .borrow()
            .update(crate::player_subtitles::Playback {
                generation: if *active { *session_generation } else { 0 },
                position: *position_seconds,
                duration: *duration_seconds,
                paused: *paused,
                buffering: *buffering || self.pending_subtitle_reset.get().is_some(),
                speed: *speed,
            });
        let audio_changed = tracks
            .iter()
            .filter(|track| track.kind == "audio")
            .position(|track| track.selected)
            .unwrap_or(0) as i32
            != previous.audio_index;
        if (expected - *position_seconds).abs() > 1.0
            || previous.speed != *speed as f32
            || audio_changed
        {
            self.subtitles.borrow().reset();
        }
        if !active {
            self.closing.set(false);
            if let Some(player) = self.player.borrow().as_ref() {
                player.set_fullscreen(false);
                player.window().set_fullscreen(false);
                let _ = player.hide();
            }
            return;
        }
        let mut audio = Vec::new();
        let mut subtitles = vec!["关闭字幕".into()];
        let mut audio_ids = Vec::new();
        let mut subtitle_ids = vec!["no".to_owned()];
        let mut audio_index = 0;
        let mut subtitle_index = 0;
        for track in tracks {
            let label = if track.title.is_empty() {
                format!("{} {}", track.id, track.language)
            } else {
                format!("{} {}", track.title, track.language)
            };
            if track.kind == "audio" {
                if track.selected {
                    audio_index = audio.len() as i32;
                }
                audio.push(label.into());
                audio_ids.push(track.id.clone());
            } else if track.kind == "sub" {
                if track.selected {
                    subtitle_index = subtitles.len() as i32;
                }
                subtitles.push(label.into());
                subtitle_ids.push(track.id.clone());
            }
        }
        let same_audio = !new_session
            && *self.audio_ids.borrow() == audio_ids
            && previous.audio.iter().eq(audio.iter().cloned());
        let same_subtitles = !new_session
            && *self.subtitle_ids.borrow() == subtitle_ids
            && previous.subtitles.iter().eq(subtitles.iter().cloned());
        *self.audio_ids.borrow_mut() = audio_ids;
        *self.subtitle_ids.borrow_mut() = subtitle_ids;
        let (caption, translation_notice) = self.subtitles.borrow().display(*position_seconds);
        let state = MediaView {
            title: title.clone().into(),
            paused: *paused,
            speed: *speed as f32,
            position: *position_seconds as f32,
            duration: *duration_seconds as f32,
            time: format!(
                "{} / {}",
                clock(*position_seconds),
                clock(*duration_seconds)
            )
            .into(),
            volume: *volume as f32,
            muted: *muted,
            buffering: *buffering,
            audio: if same_audio {
                previous.audio
            } else {
                ModelRc::new(VecModel::from(audio))
            },
            subtitles: if same_subtitles {
                previous.subtitles
            } else {
                ModelRc::new(VecModel::from(subtitles))
            },
            audio_index,
            subtitle_index,
            translating: self.subtitles.borrow().enabled(),
            caption: caption.into(),
            translation_notice: translation_notice.into(),
        };
        *self.view.borrow_mut() = state.clone();
        if let Some(player) = self.player.borrow().as_ref() {
            player.set_state(state);
        }
        let needs_window = self
            .player
            .borrow()
            .as_ref()
            .is_none_or(|player| !player.window().is_visible());
        if !self.closing.get() && (new_session || needs_window) {
            self.show_player();
        }
    }

    pub fn response(&self, response: &CorePipeResponse) {
        let id = match response {
            CorePipeResponse::Events { request_id, .. }
            | CorePipeResponse::PlayerThumbnail { request_id, .. } => Some(*request_id),
            CorePipeResponse::Error { request_id, .. } => *request_id,
            _ => None,
        };
        if id.is_some_and(|id| self.pending_controls.borrow_mut().remove(&id)) {
            if let Some(message) = crate::core_feedback::response_error(response) {
                self.notice(message);
            }
        }
        if self.pending_stop.get().is_some() && self.pending_stop.get() == id {
            self.pending_stop.set(None);
            if crate::core_feedback::response_error(response).is_some() {
                self.closing.set(false);
                self.resyncing.set(true);
                if let Some(player) = self.player.borrow().as_ref() {
                    let _ = player.show();
                    native_window::activate(player.window());
                }
                self.status();
            }
        }
        if let Some(id) = id {
            let success = matches!(response, CorePipeResponse::Events { events, .. }
                if !events.iter().any(|event| matches!(event.event, CoreEvent::Error { .. })));
            if self.subtitles.borrow().playback_response(id, success) && !success {
                self.notice("字幕播放控制失败，请手动控制播放");
            }
        }
        if self.pending_subtitle_reset.get().is_some() && self.pending_subtitle_reset.get() == id {
            self.pending_subtitle_reset.set(None);
            self.subtitles.borrow().suspend();
            if matches!(response, CorePipeResponse::Error { .. }) {
                self.status();
            }
        }
        if self.pending_status.get().is_some() && self.pending_status.get() == id {
            self.pending_status.set(None);
        }
        let pending = self
            .pending_embed
            .borrow()
            .as_ref()
            .filter(|(request_id, _, _)| Some(*request_id) == id)
            .cloned();
        let had_pending = pending.is_some();
        if let Some((_, session, host)) = pending {
            self.pending_embed.borrow_mut().take();
            let success = matches!(response,CorePipeResponse::Events {events,..} if !events.iter().any(|e|matches!(e.event,CoreEvent::Error {..})));
            if success && session == self.session.get() {
                #[cfg(windows)]
                if self
                    .confirmed_host
                    .borrow()
                    .as_ref()
                    .is_some_and(|previous| previous.exposes_parent_pixels(&host))
                {
                    if let Some(player) = self.player.borrow().as_ref() {
                        native_window::repaint_video_parent(player.window());
                    }
                }
                self.confirmed_host.replace(Some(host));
            } else {
                self.next_embed_attempt
                    .set(Instant::now() + Duration::from_secs(2));
                self.status();
            }
        }
        if let Some((_, session, seconds)) = self
            .pending_thumbnail
            .get()
            .filter(|(request_id, _, _)| Some(*request_id) == id)
        {
            self.pending_thumbnail.set(None);
            if session != self.session.get() || !self.active.get() {
                return;
            }
            // A late frame only applies while the pointer still hovers that second.
            if self
                .hover_preview
                .get()
                .is_none_or(|(target, _)| target != seconds)
            {
                return;
            }
            self.shown_preview.set(Some(seconds));
            if let CorePipeResponse::PlayerThumbnail { jpeg_base64, .. } = response {
                if let Ok(image) = thumbnail(jpeg_base64) {
                    self.set_thumbnail(image);
                    self.thumbnail_shown.set(true);
                }
            }
        }
        if let CorePipeResponse::Error { message, .. } = response {
            if had_pending {
                self.notice(message);
            }
        }
    }

    pub fn resynchronize(&self) {
        // Event-stream recovery need not mean a new playback session. Keep the
        // close intent and its stop request until Core resolves that session.
        self.sequence.set(0);
        self.resyncing.set(true);
        // Keep the visible player stable until Core reports its current state.
        self.confirmed_host.borrow_mut().take();
        self.pending_embed.borrow_mut().take();
        self.pending_status.set(None);
        self.next_status.set(Instant::now());
        self.pending_thumbnail.set(None);
        self.pending_subtitle_reset.set(None);
        let pending_stop = self.pending_stop.get();
        self.pending_controls
            .borrow_mut()
            .retain(|id| Some(*id) == pending_stop);
        self.seek.set(None);
        self.volume.set(None);
        self.set_thumbnail(slint::Image::default());
        self.hover_preview.set(None);
        self.shown_preview.set(None);
        self.thumbnail_shown.set(false);
        self.subtitles.borrow().clear_pending_control();
        self.status();
    }

    fn set_thumbnail(&self, image: slint::Image) {
        if image.size().width == 0 {
            if let Some(window) = self.preview_window.borrow().as_ref() {
                window.set_thumbnail(image);
                let _ = window.hide();
            }
            return;
        }
        if self.preview_window.borrow().is_none() {
            let Ok(window) = native_window::create_media_preview() else {
                return;
            };
            native_window::inherit_appearance(&window, &self.main);
            *self.preview_window.borrow_mut() = Some(window);
        }
        if let Some(window) = self.preview_window.borrow().as_ref() {
            window.set_thumbnail(image);
            let seconds = self.shown_preview.get().unwrap_or_default() as u64;
            window.set_time(
                format!(
                    "{:02}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
                .into(),
            );
            let _ = native_window::show_non_activating(window, false, true);
        }
        self.position_preview();
    }

    fn position_preview(&self) {
        let preview = self.preview_window.borrow();
        let Some(window) = preview
            .as_ref()
            .filter(|w| w.get_thumbnail().size().width > 0)
        else {
            return;
        };
        // Winit may create the native window after show() returns. Keep the
        // requested visibility while that creation is pending.
        #[cfg(windows)]
        if native_window::hwnd(window.window()).is_none() {
            return;
        }
        let player = self.player.borrow();
        let Some(player) = player.as_ref() else {
            return;
        };
        let (parent, x, y) = (
            player.window(),
            player.get_preview_x(),
            player.get_preview_y(),
        );
        if native_window::position_media_preview(parent, window.window(), x, y) {
            if !window.window().is_visible() {
                let _ = native_window::show_non_activating(window, false, true);
            }
        } else {
            let _ = window.hide();
        }
    }

    fn tick(&self) {
        // Await the current session before embedding again or releasing a pause owned by subtitles.
        if self.closing.get() || self.resyncing.get() {
            if Instant::now() >= self.next_status.get() {
                self.status();
            }
            return;
        }
        if !self.active.get() {
            return;
        }
        if let Some(value) = self.seek.take().filter(|v| v.is_finite() && *v >= 0.0) {
            self.command(format!("seek_to:{value:.3}"));
        }
        let subtitles = self.subtitles.borrow();
        let mut view = self.view.borrow().clone();
        let position = view.position as f64
            + if !view.paused && !view.buffering {
                self.position_updated.get().elapsed().as_secs_f64().min(1.0) * view.speed as f64
            } else {
                0.0
            };
        let (caption, notice) = subtitles.display(position);
        if let Some(paused) = subtitles.playback_action(position) {
            let id = (self.id)();
            subtitles.playback_command_sent(id, paused);
            let sent = (self.request)(CorePipeRequest::PlayerControl {
                request_id: id,
                session_generation: self.session.get(),
                action: if paused { "pause" } else { "resume" }.into(),
            });
            if !sent {
                subtitles.playback_response(id, false);
                self.notice("字幕播放控制未发送，请手动控制播放");
            }
        }
        view.translating = subtitles.enabled();
        view.caption = caption.into();
        view.translation_notice = notice.into();
        *self.view.borrow_mut() = view.clone();
        if let Some(player) = self.player.borrow().as_ref() {
            player.set_state(view);
        }
        if let Some(value) = self
            .volume
            .take()
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0))
        {
            self.command(format!("volume:{value:.1}"));
        }
        if let Some((seconds, ready)) = self.hover_preview.get() {
            if Instant::now() >= ready && self.shown_preview.get() != Some(seconds) {
                self.preview(seconds);
            }
        }
        self.position_preview();
        let host = self.host();
        if host.parent.is_some() && Instant::now() >= self.next_status.get() {
            self.status();
        }
        if self.pending_embed.borrow().is_some()
            || Instant::now() < self.next_embed_attempt.get()
            || self.confirmed_host.borrow().as_ref() == Some(&host)
        {
            return;
        }
        let id = (self.id)();
        let generation = self.layout.get().saturating_add(1);
        let embed = PlayerEmbed {
            session_generation: self.session.get(),
            layout_generation: generation,
            parent_hwnd: host.parent,
            x: host.x,
            y: host.y,
            width: host.width,
            height: host.height,
        };
        if (self.request)(CorePipeRequest::PlayerEmbed {
            request_id: id,
            embed,
        }) {
            self.layout.set(generation);
            *self.pending_embed.borrow_mut() = Some((id, self.session.get(), host));
        }
    }

    fn host(&self) -> VideoHost {
        let player = self.player.borrow();
        match player.as_ref().filter(|_| !self.closing.get()) {
            Some(player) => video_host(
                player.window(),
                player.get_video_x(),
                player.get_video_y(),
                player.get_video_width(),
                player.get_video_height(),
            ),
            None => VideoHost::hidden(),
        }
    }
}

fn video_host(window: &slint::Window, x: f32, y: f32, width: f32, height: f32) -> VideoHost {
    if !window.is_visible() || width <= 0.0 || height <= 0.0 {
        return VideoHost::hidden();
    }
    #[cfg(windows)]
    {
        use slint::winit_030::WinitWindowAccessor;
        if window
            .with_winit_window(|native| native.is_minimized().unwrap_or(false))
            .unwrap_or(false)
        {
            return VideoHost::hidden();
        }
    }
    let Some(parent) = native_window::hwnd(window) else {
        return VideoHost::hidden();
    };
    let scale = window.scale_factor();
    VideoHost {
        parent: Some(parent),
        x: (x * scale).round().max(0.0) as i32,
        y: (y * scale).round().max(0.0) as i32,
        width: (width * scale).round().clamp(1.0, 16384.0) as i32,
        height: (height * scale).round().clamp(1.0, 16384.0) as i32,
    }
}

fn clock(seconds: f64) -> String {
    let seconds = if seconds.is_finite() {
        seconds.max(0.0) as u64
    } else {
        0
    };
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn thumbnail(encoded: &str) -> Result<slint::Image, String> {
    if encoded.len() > 512 * 1024 {
        return Err("预览图超过大小限制".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "预览图编码无效")?;
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(512);
    limits.max_image_height = Some(512);
    limits.max_alloc = Some(2 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| format!("预览图无法读取：{error}"))?
        .to_rgba8();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    );
    Ok(slint::Image::from_rgba8(buffer))
}

#[cfg(test)]
mod tests;
