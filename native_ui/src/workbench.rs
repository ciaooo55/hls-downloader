mod rendering;
use rendering::*;
mod actions;
mod clipboard;
mod details;
mod dialogs;
mod editor;
mod responses;
pub(crate) use clipboard::apply_passive_clipboard_prefill;
#[cfg(test)]
use clipboard::passive_clipboard_url_prefill;
mod worker;
use worker::*;

use crate::queue_editor::QueueEditor;
use crate::resource_tools::ResourceTools;
use crate::{
    file_dialogs, native_window, settings_editor::SettingsEditor, task_list::TaskList,
    DetailsWindow, NavigationRow, TaskEditorWindow, TaskMenuRow, TaskRow, Tokens, WorkbenchWindow,
};
use hls_client::{
    CoreCommand, CoreEvent, CoreIpcClient, CorePipeRequest, CorePipeResponse, EventEnvelope,
    ResourceKind, StreamVariant, TaskSnapshot, TaskSpec,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::mpsc,
};

enum WorkbenchJob {
    Request(Box<CorePipeRequest>),
    Snapshot(u64),
    Batch(u64, Vec<CoreCommand>),
}

struct QueueSave {
    request_id: u64,
    saved_profiles: Vec<hls_client::QueueProfile>,
    assignment: Option<(Vec<String>, String)>,
}

struct SubmittingHandoff {
    handoff_id: String,
    abandoned: bool,
}

pub struct Workbench {
    pub window: WorkbenchWindow,
    state: Rc<RefCell<TaskList>>,
    rows: Rc<VecModel<TaskRow>>,
    navigation: Rc<VecModel<NavigationRow>>,
    menu: Rc<VecModel<TaskMenuRow>>,
    positions: RefCell<HashMap<String, usize>>,
    commands: RefCell<mpsc::SyncSender<WorkbenchJob>>,
    editor_commands: RefCell<mpsc::SyncSender<WorkbenchJob>>,
    resource_commands: mpsc::SyncSender<WorkbenchJob>,
    system_commands: mpsc::SyncSender<WorkbenchJob>,
    next_id: Cell<u64>,
    editor: Rc<RefCell<Option<TaskEditorWindow>>>,
    editor_id: Cell<u64>,
    editor_variants: RefCell<Vec<StreamVariant>>,
    editor_queues: RefCell<Vec<hls_client::QueueProfile>>,
    editor_handoff: RefCell<Option<hls_client::ResourceOffer>>,
    editor_submitting_handoffs: RefCell<HashMap<u64, SubmittingHandoff>>,
    details: RefCell<Option<(String, DetailsWindow)>>,
    details_full_log: Cell<bool>,
    /// Request id of the pending "refresh log" from the details window.
    details_log_request: Cell<Option<u64>>,
    settings: RefCell<Option<SettingsEditor>>,
    settings_response: RefCell<Option<CorePipeResponse>>,
    settings_open_id: Cell<Option<u64>>,
    settings_save_id: Cell<Option<u64>>,
    speed_limit_toggle: RefCell<Option<(u64, u64, bool, u64)>>,
    queues: RefCell<Option<QueueEditor>>,
    queues_open_id: Cell<Option<u64>>,
    queue_save: RefCell<Option<QueueSave>>,
    tools: RefCell<Option<Rc<ResourceTools>>>,
    media: RefCell<Option<Rc<crate::media_controller::MediaController>>>,
    system: RefCell<Option<Rc<crate::system_tools::SystemTools>>>,
    service_settings: RefCell<Option<Rc<crate::service_settings::ServiceSettings>>>,
    cast: RefCell<Option<Rc<crate::cast_tools::CastTools>>>,
    exports: RefCell<HashMap<u64, PathBuf>>,
    outstanding: RefCell<HashSet<u64>>,
    dropped_paths: RefCell<Vec<String>>,
    closing: Cell<bool>,
    engine_online: Cell<bool>,
    /// Core's `default_concurrency` setting: the idle denominator of the connection pill.
    default_concurrency: Cell<u32>,
    notice_expires_at: Cell<Option<std::time::Instant>>,
    status_timer: slint::Timer,
}

impl Workbench {
    const NOTICE_AUTO_DISMISS: std::time::Duration = std::time::Duration::from_secs(5);

    pub fn set_engine_online(&self, online: bool) {
        self.engine_online.set(online);
        self.window.set_engine_online(online);
        self.window.set_connection(
            if online {
                "下载引擎已连接"
            } else {
                "正在重连下载引擎…"
            }
            .into(),
        );
    }

    pub fn set_browser_connected(&self, connected: bool) {
        self.window.set_browser_status(
            if connected {
                "浏览器已连接"
            } else {
                "浏览器未连接"
            }
            .into(),
        );
    }

    pub fn show_notice(&self, tone: &str, message: impl Into<slint::SharedString>) {
        self.show_notice_at(tone, message, std::time::Instant::now());
    }

    fn show_notice_at(
        &self,
        tone: &str,
        message: impl Into<slint::SharedString>,
        now: std::time::Instant,
    ) {
        let message: slint::SharedString = message.into();
        if message.is_empty() {
            self.clear_notice();
            return;
        }
        let normalized = match tone {
            "error" | "warning" | "success" => tone,
            _ => "info",
        };
        self.window.set_notice_show_all(false);
        self.window.set_notice_tone(normalized.into());
        self.window.set_notice(message);
        if matches!(normalized, "info" | "success") {
            self.notice_expires_at
                .set(Some(now + Self::NOTICE_AUTO_DISMISS));
        } else {
            self.notice_expires_at.set(None);
        }
    }

    pub fn clear_notice(&self) {
        self.notice_expires_at.set(None);
        self.window.set_notice_show_all(false);
        if !self.window.get_notice().is_empty() {
            self.window.set_notice("".into());
        }
    }

    fn expire_notice_at(&self, now: std::time::Instant) {
        if let Some(deadline) = self.notice_expires_at.get() {
            if now >= deadline {
                self.clear_notice();
            }
        }
    }

    fn apply_appearance(&self, dark: bool, reduce_motion: bool) {
        native_window::apply_appearance(&self.window, dark, reduce_motion);
        if let Some(editor) = self.editor.borrow().as_ref() {
            native_window::inherit_appearance(editor, &self.window);
        }
        if let Some((_, details)) = self.details.borrow().as_ref() {
            native_window::inherit_appearance(details, &self.window);
        }
        if let Some(queues) = self.queues.borrow().as_ref() {
            native_window::inherit_appearance(&queues.window, &self.window);
        }
        if let Some(tools) = self.tools.borrow().as_ref() {
            native_window::inherit_appearance(&tools.window, &self.window);
        }
        if let Some(service) = self.service_settings.borrow().as_ref() {
            native_window::inherit_appearance(&service.window, &self.window);
        }
        if let Some(cast) = self.cast.borrow().as_ref() {
            cast.sync_appearance();
        }
        if let Some(system) = self.system.borrow().as_ref() {
            system.sync_appearance();
        }
        if let Some(media) = self.media.borrow().as_ref() {
            media.sync_appearance();
        }

        if let Some(editor) = self.settings.borrow().as_ref() {
            native_window::inherit_appearance(&editor.window, &self.window);
        }
    }

    fn refresh_theme(&self) {
        let response = self.settings_response.borrow();
        let Some(response) = response.as_ref() else {
            return;
        };
        let mode = crate::theme::ThemeMode::from_response(Some(response));
        let dark = mode.is_dark();
        let tokens = self.window.global::<Tokens>();
        if tokens.get_dark() != dark {
            self.apply_appearance(dark, tokens.get_reduce_motion());
        }
    }

    fn spawn_command_worker(
        window: &WorkbenchWindow,
        capacity: usize,
    ) -> mpsc::SyncSender<WorkbenchJob> {
        let weak = window.as_weak();
        let mut client = None;
        let mut last_request = std::time::Instant::now();
        Self::spawn_job_worker(capacity, move |job| {
            let response = execute_workbench_job(
                &mut client,
                &mut last_request,
                std::time::Instant::now(),
                job,
                CoreIpcClient::connect,
                |client, request| client.request(request),
                |client| client.snapshot_state_with_browser(),
            );
            let Ok(json) = serde_json::to_string(&response) else {
                return true;
            };
            weak.upgrade_in_event_loop(move |ui| ui.invoke_response_json(json.into()))
                .is_ok()
        })
    }

    fn spawn_job_worker(
        capacity: usize,
        mut dispatch: impl FnMut(WorkbenchJob) -> bool + Send + 'static,
    ) -> mpsc::SyncSender<WorkbenchJob> {
        let (commands, jobs) = mpsc::sync_channel(capacity);
        std::thread::spawn(move || {
            while let Ok(job) = jobs.recv() {
                if !dispatch(job) {
                    break;
                }
            }
        });
        commands
    }

    pub fn new(
        tasks: Vec<TaskSnapshot>,
        sequence: u64,
        browser_connected: bool,
        dark: bool,
        reduce_motion: bool,
    ) -> Result<Rc<Self>, slint::PlatformError> {
        let window = WorkbenchWindow::new()?;
        window.set_product_version(env!("CARGO_PKG_VERSION").into());
        window.set_browser_status(
            if browser_connected {
                "浏览器已连接"
            } else {
                "浏览器未连接"
            }
            .into(),
        );
        native_window::apply_appearance(&window, dark, reduce_motion);
        let state = Rc::new(RefCell::new(TaskList::default()));
        state.borrow_mut().replace(tasks, sequence);
        let rows = Rc::new(VecModel::default());
        window.set_tasks(ModelRc::from(rows.clone()));
        let navigation = Rc::new(VecModel::default());
        window.set_navigation(ModelRc::from(navigation.clone()));
        let menu = Rc::new(VecModel::default());
        window.set_task_menu(ModelRc::from(menu.clone()));
        let commands = Self::spawn_command_worker(&window, 32);
        // Task setup and resource tools can each wait for network metadata.
        let editor_commands = Self::spawn_command_worker(&window, 8);
        let resource_commands = Self::spawn_command_worker(&window, 8);
        let system_commands = Self::spawn_command_worker(&window, 8);
        let controller = Rc::new(Self {
            window,
            state,
            rows,
            navigation,
            menu,
            positions: RefCell::new(HashMap::new()),
            commands: RefCell::new(commands),
            editor_commands: RefCell::new(editor_commands),
            resource_commands,
            system_commands,
            next_id: Cell::new(1),
            editor: Rc::new(RefCell::new(None)),
            editor_id: Cell::new(0),
            editor_variants: RefCell::new(Vec::new()),
            editor_queues: RefCell::new(crate::queue_editor::ordered_profiles(&[])),
            editor_handoff: RefCell::new(None),
            editor_submitting_handoffs: RefCell::new(HashMap::new()),
            details: RefCell::new(None),
            details_full_log: Cell::new(false),
            details_log_request: Cell::new(None),
            settings: RefCell::new(None),
            settings_response: RefCell::new(None),
            settings_open_id: Cell::new(None),
            settings_save_id: Cell::new(None),
            speed_limit_toggle: RefCell::new(None),
            exports: RefCell::new(HashMap::new()),
            queues: RefCell::new(None),
            queues_open_id: Cell::new(None),
            queue_save: RefCell::new(None),
            tools: RefCell::new(None),
            media: RefCell::new(None),
            system: RefCell::new(None),
            service_settings: RefCell::new(None),
            cast: RefCell::new(None),
            status_timer: slint::Timer::default(),
            outstanding: RefCell::new(HashSet::new()),
            closing: Cell::new(false),
            engine_online: Cell::new(true),
            default_concurrency: Cell::new(12),
            notice_expires_at: Cell::new(None),
            dropped_paths: RefCell::new(Vec::new()),
        });
        let request_owner = Rc::downgrade(&controller);
        let id_owner = Rc::downgrade(&controller);
        let media = crate::media_controller::MediaController::new(
            controller.window.clone_strong(),
            Rc::new(move |request| {
                request_owner
                    .upgrade()
                    .is_some_and(|this| this.request(request))
            }),
            Rc::new(move || id_owner.upgrade().map_or(0, |this| this.id())),
        );
        *controller.media.borrow_mut() = Some(media);
        let request_owner = Rc::downgrade(&controller);
        let id_owner = Rc::downgrade(&controller);
        *controller.system.borrow_mut() = Some(crate::system_tools::SystemTools::new(
            controller.window.clone_strong(),
            Rc::new(move |request| {
                request_owner.upgrade().is_some_and(|this| {
                    this.enqueue(
                        &this.system_commands,
                        WorkbenchJob::Request(Box::new(request)),
                    )
                })
            }),
            Rc::new(move || id_owner.upgrade().map_or(0, |this| this.id())),
        )?);
        let id_owner = Rc::downgrade(&controller);
        *controller.cast.borrow_mut() = Some(crate::cast_tools::CastTools::new(
            controller.window.clone_strong(),
            Rc::new(move || id_owner.upgrade().map_or(0, |this| this.id())),
        )?);
        controller.bind();
        #[cfg(windows)]
        {
            use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
            let weak = controller.window.as_weak();
            let frame_trace = std::env::var_os("HLS_V7_PRESENTER_FRAME_TRACE");
            let trace_started = std::time::Instant::now();
            let mut frame_times = Vec::new();
            controller
                .window
                .window()
                .on_winit_window_event(move |window, event| {
                    match event {
                        winit::event::WindowEvent::RedrawRequested if frame_trace.is_some() => {
                            if frame_times.len() < 4096 {
                                frame_times.push(trace_started.elapsed().as_secs_f64());
                            }
                        }
                        winit::event::WindowEvent::CloseRequested => {
                            if let Some(path) = frame_trace.as_ref() {
                                if let Ok(data) = serde_json::to_vec(&frame_times) {
                                    let _ = std::fs::write(path, data);
                                }
                            }
                        }
                        winit::event::WindowEvent::Resized(size) => {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_viewport_width(size.width as f32 / window.scale_factor());
                                ui.set_viewport_height(size.height as f32 / window.scale_factor());
                                ui.invoke_viewport_resized(
                                    size.width as f32 / window.scale_factor(),
                                );
                            }
                        }
                        winit::event::WindowEvent::HoveredFile(_) => {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_file_drop_hover(true);
                            }
                        }
                        winit::event::WindowEvent::HoveredFileCancelled => {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_file_drop_hover(false);
                            }
                        }
                        winit::event::WindowEvent::DroppedFile(path) => {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_file_drop_hover(false);
                                ui.invoke_files_dropped(ModelRc::new(VecModel::from(vec![path
                                    .to_string_lossy()
                                    .into_owned()
                                    .into()])));
                            }
                        }
                        _ => {}
                    }
                    EventResult::Propagate
                });
        }
        controller.render();
        controller.render_columns();
        // Follow the system light/dark switch when it is broadcast, instead of polling.
        native_window::on_system_theme_changed({
            let weak = Rc::downgrade(&controller);
            move || {
                if let Some(this) = weak.upgrade() {
                    this.refresh_theme();
                }
            }
        });
        let weak = Rc::downgrade(&controller);
        let tick = Cell::new(0u32);
        // 4 Hz for drops, notices and release; the status bar, details window and a
        // deferred re-sort refresh at 1 Hz.
        controller.status_timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(250),
            move || {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let n = tick.get().wrapping_add(1);
                tick.set(n);
                let paths = std::mem::take(&mut *this.dropped_paths.borrow_mut());
                if !paths.is_empty() {
                    this.send(CoreCommand::ImportPaths { paths });
                }
                let now = std::time::Instant::now();
                this.expire_notice_at(now);
                let visible = this.window.window().is_visible();
                if !visible && this.ready_to_release() {
                    this.window.invoke_request_close();
                    return;
                }
                if n.is_multiple_of(4) {
                    let view_revision = this.state.borrow().view_revision;
                    let resorted = this.state.borrow_mut().flush_resort();
                    if resorted && this.state.borrow().view_revision != view_revision {
                        this.render();
                    } else if visible {
                        this.render_status();
                    }
                    this.render_details();
                    if let Some(tools) = this.tools.borrow().as_ref() {
                        tools.poll();
                    }
                }
            },
        );
        controller.request(CorePipeRequest::LoadSettings {
            request_id: controller.id(),
        });
        Ok(controller)
    }

    fn bind(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.on_viewport_resized(move |_| {
            if let Some(this) = weak.upgrade() {
                this.render_columns();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_inspector_opened(move || {
            if let Some(this) = weak.upgrade() {
                this.render_columns();
                this.render_inspector();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_dismiss_notice(move || {
            if let Some(this) = weak.upgrade() {
                this.clear_notice();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_place_row(move |id, target| {
            if let Some(this) = weak.upgrade() {
                let state = this.state.borrow();
                if state.sort != "queue:asc" && state.sort != "queue" {
                    this.show_notice("warning", "请先在工具中选择“队列顺序”，再拖动排序");
                    return;
                }
                if id == target {
                    return;
                }
                let Some(source) = state.tasks.get(id.as_str()) else {
                    return;
                };
                let Some(destination) = state.tasks.get(target.as_str()) else {
                    return;
                };
                if source.queue_id != destination.queue_id {
                    this.show_notice("warning", "请使用“移动到队列”跨队列调整任务");
                    return;
                }
                let before = if source.queue_index < destination.queue_index {
                    state
                        .visible
                        .iter()
                        .filter_map(|key| state.tasks.get(key))
                        .filter(|t| {
                            t.queue_id == source.queue_id && t.queue_index > destination.queue_index
                        })
                        .min_by_key(|t| t.queue_index)
                        .map_or(String::new(), |t| t.task_id.clone())
                } else {
                    target.to_string()
                };
                this.send(CoreCommand::PlaceQueue {
                    task_id: id.to_string(),
                    before_id: before,
                });
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_select_row(move |id, ctrl, shift| {
            if let Some(this) = weak.upgrade() {
                this.state.borrow_mut().select(&id, ctrl, shift);
                this.render_selection();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_begin_box_selection(move |additive| {
            if let Some(this) = weak.upgrade() {
                this.state.borrow_mut().begin_box_selection(additive);
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_box_select(move |first, end| {
            if let Some(this) = weak.upgrade() {
                this.state
                    .borrow_mut()
                    .select_box(first.max(0) as usize, end.max(0) as usize);
                this.render_selection();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_end_box_selection(move || {
            if let Some(this) = weak.upgrade() {
                this.state.borrow_mut().end_box_selection();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_filter(move |filter| {
            if let Some(this) = weak.upgrade() {
                let mut state = this.state.borrow_mut();
                state.filter = if state.filter == filter.as_str()
                    && (filter.starts_with("queue:") || filter.starts_with("category:"))
                {
                    "all".into()
                } else {
                    filter.into()
                };
                state.rebuild();
                drop(state);
                this.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_query_edited(move |query| {
            if let Some(this) = weak.upgrade() {
                this.state.borrow_mut().query = query.into();
                this.state.borrow_mut().rebuild();
                this.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_sort(move |sort| {
            if let Some(this) = weak.upgrade() {
                let mut state = this.state.borrow_mut();
                // Clicking a column header cycles ascending → descending → queue order (drag reorder).
                let same_column = state.sort.split(':').next() == Some(sort.as_str());
                state.sort = match (same_column, state.sort.ends_with(":desc")) {
                    (true, true) => "queue:asc".into(),
                    (true, false) => format!("{sort}:desc"),
                    (false, _) => format!("{sort}:asc"),
                };
                let stored = state.sort.clone();
                state.rebuild();
                drop(state);
                this.render();
                if sort != "eta" {
                    this.send(CoreCommand::SetSetting {
                        key: "task_sort".into(),
                        value: stored.into(),
                    });
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_key_command(move |action, control, shift| {
            if let Some(this) = weak.upgrade() {
                let mut state = this.state.borrow_mut();
                match action.as_str() {
                    "select_all" => state.selected = state.visible.iter().cloned().collect(),
                    "clear_selection" => {
                        state.end_box_selection();
                        state.selected.clear();
                    }
                    "toggle_pause" => {
                        let targets: Vec<_> = state
                            .visible
                            .iter()
                            .filter(|id| state.selected.contains(*id))
                            .filter_map(|id| state.tasks.get(id))
                            .collect();
                        let should_pause = targets
                            .iter()
                            .any(|task| task_action_allowed(task, "pause"));
                        let should_start = !should_pause
                            && targets.iter().any(|task| task_start_action(task).is_some());
                        drop(state);
                        if should_pause {
                            this.action("pause");
                        } else if should_start {
                            this.action("start");
                        }
                        return;
                    }
                    "up" | "down" => {
                        let selected = state
                            .anchor
                            .as_ref()
                            .and_then(|id| state.visible.iter().position(|value| value == id));
                        if !state.visible.is_empty() {
                            let target = match (action.as_str(), selected) {
                                ("up", Some(index)) => index.saturating_sub(1),
                                ("down", Some(index)) => (index + 1).min(state.visible.len() - 1),
                                _ => 0,
                            };
                            let id = state.visible[target].clone();
                            state.select(&id, control, shift);
                        }
                    }
                    _ => {}
                }
                drop(state);
                this.render_selection();
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_action(move |action| {
            if let Some(this) = weak.upgrade() {
                this.action(action.as_str());
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_files_dropped(move |paths| {
            if let Some(this) = weak.upgrade() {
                // Winit delivers a separate event for every file in one Explorer drop.
                // Submit them together on the next tick so Core can report partial success.
                let mut pending = this.dropped_paths.borrow_mut();
                for path in paths.iter().map(String::from) {
                    if !pending.contains(&path) {
                        pending.push(path);
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.window.on_response_json(move |json| {
            if let Some(this) = weak.upgrade() {
                match serde_json::from_str::<CorePipeResponse>(&json) {
                    Ok(response) => this.response(response),
                    Err(error) => this.show_notice("error", format!("响应无法读取：{error}")),
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.window.window().on_close_requested(move || {
            if let Some(this) = weak.upgrade() {
                this.close();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    pub fn show(&self) -> Result<(), slint::PlatformError> {
        self.show_for_launch(None)
    }

    pub fn show_for_launch(&self, launch_id: Option<String>) -> Result<(), slint::PlatformError> {
        self.closing.set(false);
        let visible = self.window.window().is_visible();
        if !visible {
            native_window::set_cloaked(self.window.window(), true);
        }
        self.window.show()?;
        if !visible {
            native_window::set_cloaked(self.window.window(), true);
        }
        #[cfg(windows)]
        {
            let weak = self.window.as_weak();
            let editor_slot = Rc::clone(&self.editor);
            let _ = slint::spawn_local(async move {
                let Some(ui) = weak.upgrade() else {
                    report_ui_ready(launch_id, "main_failed");
                    return;
                };
                use slint::winit_030::WinitWindowAccessor;
                if ui.window().winit_window().await.is_err() || !ui.window().is_visible() {
                    native_window::set_cloaked(ui.window(), false);
                    report_ui_ready(launch_id, "main_failed");
                    return;
                }
                if !visible {
                    native_window::set_cloaked(ui.window(), true);
                }
                native_window::apply_theme(&ui, ui.global::<Tokens>().get_dark());
                if !visible {
                    native_window::restore_geometry(ui.window());
                }
                native_window::set_cloaked(ui.window(), false);
                native_window::activate(ui.window());
                if let Some(editor) = editor_slot.borrow().as_ref() {
                    if editor.window().is_visible() {
                        native_window::activate(editor.window());
                    }
                }
                // Windows can refuse foreground activation. The receipt confirms
                // the window is visible and can be reached from the taskbar.
                report_ui_ready(launch_id, "main");
            });
        }
        #[cfg(not(windows))]
        {
            if !visible {
                native_window::restore_geometry(self.window.window());
            }
            native_window::set_cloaked(self.window.window(), false);
            report_ui_ready(launch_id, "main");
        }
        Ok(())
    }

    fn close(&self) {
        let was_visible = self.window.window().is_visible();
        native_window::save_geometry(self.window.window());
        let _ = self.window.hide();
        self.closing.set(true);
        if was_visible {
            notify_tray_close_once();
        }
    }
}

fn notify_tray_close_once() {
    let marker = native_window::ui_directory().join("tray-close-hint.marker");
    if marker.is_file() {
        return;
    }
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&marker, b"1\n").is_ok() {
        hls_client::notify_minimized_to_tray();
    }
}

impl Workbench {
    pub fn ready_to_release(&self) -> bool {
        self.closing.get()
            && !self.window.window().is_visible()
            && self.outstanding.borrow().is_empty()
            && self.dropped_paths.borrow().is_empty()
            && !self
                .editor
                .borrow()
                .as_ref()
                .is_some_and(|w| w.window().is_visible())
            && !self
                .details
                .borrow()
                .as_ref()
                .is_some_and(|(_, w)| w.window().is_visible())
            && !self
                .settings
                .borrow()
                .as_ref()
                .is_some_and(|w| w.window.window().is_visible())
            && !self
                .queues
                .borrow()
                .as_ref()
                .is_some_and(|w| w.window.window().is_visible())
            && !self
                .tools
                .borrow()
                .as_ref()
                .is_some_and(|w| w.keeps_ui_alive())
            && !self
                .service_settings
                .borrow()
                .as_ref()
                .is_some_and(|w| w.window.window().is_visible())
            && !self
                .media
                .borrow()
                .as_ref()
                .is_some_and(|media| media.keeps_ui_alive())
            && !self
                .system
                .borrow()
                .as_ref()
                .is_some_and(|system| system.keeps_ui_alive())
            && !self
                .cast
                .borrow()
                .as_ref()
                .is_some_and(|cast| cast.keeps_ui_alive())
    }

    pub fn replace(&self, tasks: Vec<TaskSnapshot>, sequence: u64) {
        self.state.borrow_mut().replace(tasks, sequence);
        self.render();
        // Reconnect snapshots skip missed events, including SettingsChanged.
        self.request(CorePipeRequest::LoadSettings {
            request_id: self.id(),
        });
        if let Some(media) = self.media.borrow().as_ref() {
            media.resynchronize();
        }
        if let Some(system) = self.system.borrow().as_ref() {
            system.resynchronize();
        }
        if let Some(cast) = self.cast.borrow().as_ref() {
            cast.resynchronize();
        }
        if let Some(tools) = self.tools.borrow().as_ref() {
            tools.resynchronize();
        }
    }

    fn merge_snapshot(&self, tasks: Vec<TaskSnapshot>, sequence: u64) {
        self.state.borrow_mut().merge_snapshot(tasks, sequence);
        self.render();
    }

    pub fn apply(self: &Rc<Self>, event: &EventEnvelope) {
        if let Some(media) = self.media.borrow().as_ref() {
            media.event(event);
        }
        if let Some(system) = self.system.borrow().as_ref() {
            system.event(event);
        }
        if let Some(cast) = self.cast.borrow().as_ref() {
            cast.event(event);
        }
        if let Some(tools) = self.tools.borrow().as_ref() {
            tools.event(event);
        }
        let view_revision = self.state.borrow().view_revision;
        let changed = self.state.borrow_mut().apply(event);
        if let Some(crate::task_list::TaskChange { id, notice }) = changed {
            if let (Some(system), Some(notice)) = (self.system.borrow().as_ref(), notice) {
                system.notify(notice);
            }
            if self.state.borrow().view_revision != view_revision {
                self.render();
            } else if let Some(index) = self.positions.borrow().get(&id).copied() {
                if let Some(task) = self.state.borrow().tasks.get(&id) {
                    self.rows
                        .set_row_data(index, row(task, self.state.borrow().selected.contains(&id)));
                }
            }
            if self.state.borrow().selected.contains(&id) {
                self.render_menu();
                self.render_inspector();
            }
        }
        match &event.event {
            CoreEvent::Error { message, .. } => {
                self.show_notice("error", message.clone());
                if let Some((_, details)) = self.details.borrow().as_ref() {
                    if details.window().is_visible() {
                        details.set_footer_tone("error".into());
                        details.set_footer_status(message.clone().into());
                    }
                }
            }
            CoreEvent::PowerActionCleared { message } => {
                self.window.set_power_action_pending(false);
                self.show_notice("info", message.clone());
            }
            CoreEvent::Toast { level, message } => {
                let tone = level.as_str();
                self.show_notice(tone, message.clone());
                if let Some((_, details)) = self.details.borrow().as_ref() {
                    if details.window().is_visible() {
                        details.set_footer_tone(tone.into());
                        details.set_footer_status(message.clone().into());
                    }
                }
            }
            CoreEvent::BrowserStatus { connected, .. } => self.set_browser_connected(*connected),
            CoreEvent::PowerActionPending { .. } => {
                self.window.set_power_action_pending(true);
            }
            CoreEvent::SettingsChanged { .. } => {
                self.request(CorePipeRequest::LoadSettings {
                    request_id: self.id(),
                });
            }
            CoreEvent::HandoffResolved { handoff_id, .. } => {
                self.editor_submitting_handoffs
                    .borrow_mut()
                    .retain(|_, entry| &entry.handoff_id != handoff_id);
                let matched = self
                    .editor_handoff
                    .borrow()
                    .as_ref()
                    .is_some_and(|offer| &offer.handoff_id == handoff_id);
                if matched {
                    self.editor_handoff.borrow_mut().take();
                    if let Some(editor) = self.editor.borrow().as_ref() {
                        if editor.window().is_visible() && editor.get_mode().as_str() == "new" {
                            editor.set_cookie("".into());
                            editor.set_headers("".into());
                            editor.set_busy(false);
                            editor::hide_task_editor(editor);
                        }
                    }
                }
            }
            CoreEvent::UiShow { surface } if surface == "main" => {
                if self.window.window().is_visible()
                    && self
                        .editor
                        .borrow()
                        .as_ref()
                        .is_some_and(|editor| editor.window().is_visible())
                {
                    if let Some(editor) = self.editor.borrow().as_ref() {
                        native_window::activate(editor.window());
                    }
                } else {
                    let _ = self.show();
                }
            }
            CoreEvent::UiShow { surface } if surface == "new_download" => {
                let _ = self.show();
                self.open_editor("new");
            }
            CoreEvent::UiShow { surface } if surface == "hide" => self.close(),
            _ => {}
        }
    }

    pub fn open_clipboard_offer(self: &Rc<Self>, urls: &[String]) {
        if urls.is_empty() {
            return;
        }
        let _ = self.show();
        let mode_action = if urls.len() > 1 { "batch" } else { "new" };
        self.open_editor_with_prefill(mode_action, false);
        if let Some(editor) = self.editor.borrow().as_ref() {
            editor.set_url(urls.join("\n").into());
            update_batch_preview(editor);
            editor.set_result_tone("info".into());
            editor.set_result(
                if urls.len() > 1 {
                    format!("已从剪贴板识别 {} 个下载链接", urls.len())
                } else {
                    "已从剪贴板识别下载链接".into()
                }
                .into(),
            );
        }
    }

    pub fn open_editor_from_offer(
        self: &Rc<Self>,
        offer: &hls_client::ResourceOffer,
        filename: &str,
        download_dir: &str,
        queue_id: &str,
    ) {
        let _ = self.show();
        self.open_editor_with_prefill("new", false);
        *self.editor_handoff.borrow_mut() = Some(offer.clone());
        if let Some(editor) = self.editor.borrow().as_ref() {
            editor.set_url(offer.url.clone().into());
            if !filename.trim().is_empty() {
                editor.set_filename(filename.trim().into());
                editor.set_suggested_filename(filename.trim() == offer.filename.trim());
            }
            if !download_dir.trim().is_empty() {
                editor.set_download_dir(download_dir.trim().into());
            }
            editor.set_kind(kind_label(offer.resource_kind).into());
            let method = offer.request_method.trim().to_ascii_uppercase();
            if matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "HEAD") {
                editor.set_method(method.into());
            }
            if offer.preferred_height > 0
                || offer.preferred_bandwidth > 0
                || !offer.preferred_variant_id.trim().is_empty()
            {
                let variant_label = if !offer.preferred_variant_id.trim().is_empty() {
                    offer.preferred_variant_id.trim().to_owned()
                } else if offer.preferred_height > 0 {
                    format!("{}p", offer.preferred_height)
                } else {
                    "已选流轨道".into()
                };
                let variant = StreamVariant {
                    label: variant_label.clone(),
                    bandwidth: offer.preferred_bandwidth,
                    height: offer.preferred_height,
                    kind: "handoff".into(),
                    name: offer.preferred_variant_id.trim().to_owned(),
                };
                let mut display_parts = vec![variant_label.clone()];
                if variant.height > 0 && variant_label != format!("{}p", variant.height) {
                    display_parts.push(format!("{}p", variant.height));
                }
                if variant.bandwidth > 0 {
                    display_parts.push(format!("{} bit/s", variant.bandwidth));
                }
                *self.editor_variants.borrow_mut() = vec![variant];
                editor.set_variants(ModelRc::new(VecModel::from(vec![display_parts
                    .join(" · ")
                    .into()])));
                editor.set_variant_index(0);
            }
            self.sync_editor_queues(editor, Some(queue_id));
            let has_advanced = editor.get_has_advanced_values();
            editor.set_advanced_expanded(has_advanced);
            editor.set_result_tone("info".into());
            editor.set_result("已载入当前下载信息，可调整高级参数后添加任务".into());
        }
    }

    fn queue_profiles(&self) -> Vec<hls_client::QueueProfile> {
        match self.settings_response.borrow().as_ref() {
            Some(CorePipeResponse::Settings { queue_profiles, .. }) => {
                crate::queue_editor::ordered_profiles(queue_profiles)
            }
            _ => crate::queue_editor::ordered_profiles(&[]),
        }
    }

    fn sync_editor_queues(&self, editor: &TaskEditorWindow, preferred_queue_id: Option<&str>) {
        let current = preferred_queue_id
            .map(str::to_owned)
            .unwrap_or_else(|| editor.get_queue_id().to_string());
        let loaded = self.settings_response.borrow().is_some();
        editor.set_queues_loaded(loaded);
        if !loaded {
            editor.set_queue_names(ModelRc::new(VecModel::from(vec![
                "正在读取下载队列…".into()
            ])));
            editor.set_queue_index(0);
            if !current.is_empty() {
                editor.set_queue_id(current.into());
            }
            return;
        }
        let profiles = self.queue_profiles();
        let names = crate::queue_editor::queue_option_names(&profiles);
        let index = crate::queue_editor::queue_index_for_id(&profiles, &current);
        let resolved_id = crate::queue_editor::queue_id_at(&profiles, index);
        *self.editor_queues.borrow_mut() = profiles;
        editor.set_queue_names(ModelRc::new(VecModel::from(names)));
        editor.set_queue_index(index);
        editor.set_queue_id(resolved_id.into());
    }

    fn id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        id
    }

    fn job(&self, job: WorkbenchJob) -> bool {
        if job_opens_shell_target(&job) {
            native_window::allow_foreground_handoff();
        }
        self.enqueue(&self.commands.borrow(), job)
    }

    fn enqueue(&self, commands: &mpsc::SyncSender<WorkbenchJob>, job: WorkbenchJob) -> bool {
        let id = match &job {
            WorkbenchJob::Snapshot(id) | WorkbenchJob::Batch(id, _) => Some(*id),
            WorkbenchJob::Request(request) => request.request_id(),
        };
        if commands.try_send(job).is_err() {
            self.show_notice("error", "操作队列已满或连接关闭，请稍后重试");
            false
        } else {
            if let Some(id) = id {
                self.outstanding.borrow_mut().insert(id);
            }
            true
        }
    }

    fn request(&self, request: CorePipeRequest) -> bool {
        self.job(WorkbenchJob::Request(Box::new(request)))
    }
    fn send(&self, command: CoreCommand) {
        self.request(CorePipeRequest::Command {
            request_id: self.id(),
            command,
        });
    }

    fn open_service_settings(self: &Rc<Self>, mode: &str, host: &str) {
        if self.settings_save_id.get().is_some() {
            self.show_notice("warning", "请等待设置保存完成");
            return;
        }
        let request_owner = Rc::downgrade(self);
        let id_owner = Rc::downgrade(self);
        match crate::service_settings::ServiceSettings::new(
            mode,
            &self.window,
            Rc::new(move |request| {
                request_owner
                    .upgrade()
                    .is_some_and(|this| this.request(request))
            }),
            Rc::new(move || id_owner.upgrade().map_or(0, |this| this.id())),
        ) {
            Ok(service) => {
                service.window.set_host(host.into());
                service
                    .window
                    .set_default_cookie(mode == "credentials" && host.is_empty());
                if let Some(previous) = self.service_settings.borrow_mut().replace(service.clone())
                {
                    previous.window.invoke_action("close".into());
                }
                service.show(native_window::hwnd(self.window.window()));
            }
            Err(error) => self.show_notice("error", error.to_string()),
        }
    }
}

fn sync_settings_edit_status(editor: &SettingsEditor) {
    if editor.window.get_busy() || editor.has_validation_errors() {
        return;
    }
    if editor.has_unsaved_changes() {
        editor.window.set_status_tone("info".into());
        editor
            .window
            .set_status("有未保存的更改，点击「保存设置」生效".into());
    } else if editor.window.get_status_tone() != "success" {
        // Keep "设置已保存" when the SettingsChanged reload that follows a save arrives.
        editor.window.set_status("".into());
    }
}

pub(crate) fn file_tile_kind(
    filename: &str,
    url: &str,
    resource_kind: ResourceKind,
) -> &'static str {
    let ext = crate::file_extension(filename).unwrap_or_default();
    match hls_client::download_category(filename, url, resource_kind) {
        "media" => "media",
        "program" => "program",
        "archive" => "archive",
        _ => {
            if matches!(
                ext.as_str(),
                "pdf"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "txt"
                    | "md"
                    | "csv"
                    | "epub"
                    | "mobi"
                    | "rtf"
                    | "json"
                    | "xml"
            ) {
                "document"
            } else {
                "file"
            }
        }
    }
}

fn command_opens_shell_target(command: &CoreCommand) -> bool {
    match command {
        CoreCommand::OpenCompleted { .. } => true,
        CoreCommand::TaskAction { action, .. } => matches!(action.as_str(), "open" | "open_folder"),
        _ => false,
    }
}

fn job_opens_shell_target(job: &WorkbenchJob) -> bool {
    match job {
        WorkbenchJob::Request(request) => matches!(
            request.as_ref(),
            CorePipeRequest::Command { command, .. } if command_opens_shell_target(command)
        ),
        WorkbenchJob::Batch(_, commands) => commands.iter().any(command_opens_shell_target),
        WorkbenchJob::Snapshot(_) => false,
    }
}

/// The editor's "类型" combo box (`ui/task_editor.slint`), in model order. The combo
/// hands its label back through the `kind` property; this table is the single place
/// where those labels map to `ResourceKind`. `None` is "let Core decide".
const EDITOR_KINDS: [(&str, Option<ResourceKind>); 5] = [
    ("自动识别", None),
    ("普通文件", Some(ResourceKind::File)),
    ("HLS", Some(ResourceKind::Hls)),
    ("DASH", Some(ResourceKind::Dash)),
    ("直播", Some(ResourceKind::Live)),
];

fn kind_label(kind: ResourceKind) -> &'static str {
    let kind = match kind {
        ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live => kind,
        ResourceKind::File | ResourceKind::Ftp | ResourceKind::Sftp => ResourceKind::File,
    };
    EDITOR_KINDS
        .iter()
        .find(|(_, value)| *value == Some(kind))
        .map_or(EDITOR_KINDS[0].0, |(label, _)| *label)
}

fn editor_kind(label: &str) -> Option<ResourceKind> {
    EDITOR_KINDS
        .iter()
        .find(|(item, _)| *item == label)
        .and_then(|(_, kind)| *kind)
}

fn selected_output_paths<'a>(
    tasks: impl Iterator<Item = &'a TaskSnapshot>,
) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    for task in tasks.filter(|task| task_action_allowed(task, "copy_file")) {
        let path = PathBuf::from(&task.output_path);
        if !path.is_absolute() {
            return Err(format!(
                "{} 的文件路径尚未就绪，请刷新任务",
                crate::task_display_name(task)
            ));
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        Err("请选择已下载的文件".into())
    } else {
        Ok(paths)
    }
}

fn task_start_action(task: &TaskSnapshot) -> Option<&'static str> {
    // Batch start excludes finished tasks; an explicit retry stays available.
    if crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed) {
        return None;
    }
    ["resume", "retry", "start"]
        .into_iter()
        .find(|action| task_action_allowed(task, action))
}

fn is_media_capable_task(task: &TaskSnapshot) -> bool {
    if matches!(
        task.resource_kind,
        ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live
    ) {
        return true;
    }
    let extension = crate::file_extension(&task.filename).unwrap_or_default();
    hls_client::media_ext::MEDIA_PLAYABLE_EXTENSIONS.contains(&extension.as_str())
        || task
            .available_actions
            .iter()
            .any(|action| matches!(action.as_str(), "play" | "cast"))
}

pub(crate) fn extract_curl_probe_url(raw: &str) -> Option<String> {
    let joined = raw
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace("^\r\n", " ")
        .replace("^\n", " ");
    let mut tokens = Vec::new();
    let mut chars = joined.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut token = String::new();
        if ch == '\'' || ch == '"' {
            let quote = ch;
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\\' && quote == '"' {
                    if let Some(escaped) = chars.next() {
                        token.push(escaped);
                    }
                } else if c == quote {
                    break;
                } else {
                    token.push(c);
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                token.push(c);
                chars.next();
            }
        }
        if !token.is_empty() {
            tokens.push(token);
        }
    }
    let is_supported = |candidate: &str| -> bool {
        let trimmed = candidate.trim_matches(|c| c == '\'' || c == '"').trim();
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return false;
        };
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ftp" | "sftp"
        ) && !rest.is_empty()
    };
    let mut i = 0;
    while i < tokens.len() {
        let current = tokens[i].as_str();
        if current == "--url" {
            if let Some(next) = tokens.get(i + 1) {
                if is_supported(next) {
                    return Some(next.trim().to_owned());
                }
            }
            i += 2;
            continue;
        }
        if let Some(rest) = current.strip_prefix("--url=") {
            let unquoted = rest.trim_matches(|c| c == '\'' || c == '"');
            if is_supported(unquoted) {
                return Some(unquoted.to_owned());
            }
        }
        if matches!(
            current,
            "-H" | "--header"
                | "-X"
                | "--request"
                | "-b"
                | "--cookie"
                | "-A"
                | "--user-agent"
                | "-e"
                | "--referer"
                | "-d"
                | "--data"
                | "--data-raw"
                | "--data-binary"
                | "-o"
                | "--output"
                | "-u"
                | "--user"
                | "-x"
                | "--proxy"
        ) {
            i += 2;
            continue;
        }
        if is_supported(current) {
            return Some(current.trim().to_owned());
        }
        i += 1;
    }
    None
}

fn selected_task_for<'a>(state: &'a TaskList, action: &str) -> Option<&'a TaskSnapshot> {
    state
        .anchor
        .as_ref()
        .filter(|id| state.selected.contains(*id) && state.is_visible(id))
        .and_then(|id| state.tasks.get(id))
        .filter(|task| task_action_allowed(task, action))
        .or_else(|| {
            state
                .visible
                .iter()
                .filter(|id| state.selected.contains(*id))
                .filter_map(|id| state.tasks.get(id))
                .find(|task| task_action_allowed(task, action))
        })
}

fn task_action_allowed(task: &TaskSnapshot, action: &str) -> bool {
    let available = |action: &str| task.available_actions.iter().any(|value| value == action);
    match action {
        "details" => true,
        "play" | "cast" | "push_tvbox" if task.output_missing => false,
        "play" | "cast" | "push_tvbox" => {
            // Core also marks ordinary finished files as ready. Only media can
            // use readiness for playback while downloading.
            let media_kind = matches!(
                task.resource_kind,
                ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live
            );
            let extension = crate::file_extension(&task.filename).unwrap_or_default();
            let media_file =
                hls_client::media_ext::MEDIA_PLAYABLE_EXTENSIONS.contains(&extension.as_str());
            (task.playback_ready && (media_kind || media_file)) || available(action)
        }
        "delete_files" => available("delete"),
        "copy_file" | "drag_file" => available("open"),
        "copy_url" => !task.url.trim().is_empty(),
        "refresh_browser" => {
            matches!(
                hls_client::TaskStatus::parse(&task.status),
                Some(hls_client::TaskStatus::Failed | hls_client::TaskStatus::Paused)
            ) && matches!(
                task.resource_kind,
                ResourceKind::File | ResourceKind::Hls | ResourceKind::Dash
            ) && is_http_like_url(&task.url)
        }
        _ => available(action),
    }
}

fn is_http_like_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.split_once("://").is_some_and(|(scheme, rest)| {
        (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            && !rest.is_empty()
    })
}

fn format_speed_limit_pill(enabled: bool, kib: u64) -> String {
    if !enabled || kib == 0 {
        return "全局限速：关".into();
    }
    format!("全局限速：{}", crate::presenter::format_speed_limit(kib))
}

fn update_batch_preview(editor: &TaskEditorWindow) {
    if editor.get_mode().as_str() != "batch" {
        return;
    }
    let expansion =
        crate::wildcard::expand_batch(&editor.get_url(), crate::wildcard::MAX_BATCH_URLS);
    let (preview, active, warning) = expansion.preview_status();
    editor.set_batch_preview(preview.into());
    editor.set_batch_preview_active(active);
    editor.set_batch_preview_warning(warning);
}

#[derive(Debug, PartialEq, Eq)]
struct EditorValidationError {
    message: String,
    advanced: bool,
}

pub(crate) fn report_ui_ready(launch_id: Option<String>, surface: &'static str) {
    if let Some(launch_id) = launch_id {
        std::thread::spawn(move || hls_client::report_workbench_launch(launch_id, surface));
    }
}

#[cfg(test)]
mod tests;
