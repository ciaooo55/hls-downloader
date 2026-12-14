//! Resident v7 Core: unique SQLite owner serving UI and Native Messaging.

use crate::core_service::{PresenterBridge, PresenterWakeMode};
use crate::{
    default_core_bind, default_v7_database_path, serve_tcp_listener, CoreCommand, CoreCoordinator,
    CoreEvent, CorePipeRequest, CorePipeResponse, PersistentCore, V7_PROTOCOL_NAME,
    V7_PROTOCOL_VERSION,
};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct CoreServer {
    coordinator: CoreCoordinator,
    notify: Arc<(Mutex<u64>, Condvar)>,
    stop: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    #[cfg(windows)]
    pipe_stops: Arc<Mutex<Vec<crate::NamedPipeStopHandle>>>,
    presenter_bridge: Arc<PresenterBridge>,
    subtitles: Arc<crate::subtitle_translate::SubtitleService>,
}

impl CoreServer {
    pub fn open_default() -> Result<Self, String> {
        let database_path = default_v7_database_path();
        let server = Self::open_path(database_path)?;
        server.set_presenter_waker(Some(Arc::new(|mode| {
            let Some(root) = crate::install_root() else {
                return;
            };
            match mode {
                PresenterWakeMode::BackgroundToast => {
                    if let Err(error) = crate::core_spawn::ensure_presenter(&root) {
                        eprintln!("presenter wake (background) failed: {error}");
                    }
                }
                PresenterWakeMode::Workbench => {
                    if !crate::spawn_desktop_ui(&root, None) {
                        eprintln!("presenter wake (workbench) failed");
                    }
                }
            }
        })));
        if hls_client::update_install::has_pending_install_result() {
            server.presenter_bridge.mark_install_result_pending();
        }
        Ok(server)
    }

    pub fn open_path(path: impl AsRef<std::path::Path>) -> Result<Self, String> {
        let started = std::time::Instant::now();
        let profile = std::env::var_os("HLS_V7_STARTUP_PROFILE").is_some();
        let mark = |stage: &str| {
            if profile {
                eprintln!(
                    "core_store_startup stage={stage} elapsed_us={}",
                    started.elapsed().as_micros()
                );
            }
        };
        // The normal open and bootstrap path also handles directories without staging support.
        if crate::store::seed_server_database(path.as_ref()).is_ok() {
            mark("seed_checked");
        } else {
            mark("seed_fallback");
        }
        let coordinator = CoreCoordinator::new(PersistentCore::open(path)?);
        mark("database_open");
        bootstrap_store(&coordinator)?;
        mark("bootstrap");
        let server = Self::from_coordinator(coordinator)?;
        mark("recovery_watchers");
        Ok(server)
    }

    pub fn in_memory() -> Result<Self, String> {
        Self::from_coordinator(CoreCoordinator::new(PersistentCore::in_memory()?))
    }

    pub fn from_coordinator(coordinator: CoreCoordinator) -> Result<Self, String> {
        coordinator.recover_startup()?;
        let notify = coordinator.event_notify()?;
        let presenter_bridge = coordinator.lock()?.presenter_bridge();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        spawn_clipboard_watch(
            coordinator.clone(),
            Arc::clone(&presenter_bridge),
            Arc::clone(&stop),
        );
        spawn_queue_scheduler(coordinator.clone(), Arc::clone(&stop));
        crate::crawl::spawn(coordinator.clone(), Arc::clone(&stop));
        Ok(Self {
            coordinator,
            notify,
            stop,
            stop_signal,
            #[cfg(windows)]
            pipe_stops: Arc::new(Mutex::new(Vec::new())),
            presenter_bridge,
            subtitles: Arc::new(crate::subtitle_translate::SubtitleService::default()),
        })
    }

    pub fn coordinator(&self) -> &CoreCoordinator {
        &self.coordinator
    }

    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    pub fn wait_until_stopped(&self, timeout: Duration) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return true;
        }
        let Ok(guard) = self.stop_signal.0.lock() else {
            return self.stop.load(Ordering::Acquire);
        };
        if *guard || self.stop.load(Ordering::Acquire) {
            return true;
        }
        let (guard, _) = self
            .stop_signal
            .1
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *guard || self.stop.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn has_event_subscribers(&self) -> bool {
        self.presenter_bridge.has_subscribers()
    }

    pub fn has_ui_subscribers(&self) -> bool {
        self.presenter_bridge.has_ui_subscribers()
    }

    pub fn set_presenter_waker(&self, waker: Option<Arc<dyn Fn(PresenterWakeMode) + Send + Sync>>) {
        self.presenter_bridge.set_waker(waker);
    }

    pub fn queue_ui_show(&self, surface: &str) {
        self.presenter_bridge
            .queue_ui_show(surface, Duration::from_secs(15));
    }

    pub fn emit_ui_show(&self, surface: &str) -> Result<(), String> {
        self.coordinator
            .lock()?
            .emit(CoreEvent::UiShow {
                surface: surface.to_string(),
            })
            .map(|_| ())
    }

    #[cfg(windows)]
    pub fn register_pipe_stop_handle(&self, handle: crate::NamedPipeStopHandle) {
        if self.stop.load(Ordering::SeqCst) {
            handle.signal();
        }
        if let Ok(mut stops) = self.pipe_stops.lock() {
            stops.push(handle);
        }
    }

    pub fn shutdown(&self) {
        self.subtitles.stop_all();
        stop_event_waiters(
            &self.notify,
            &self.stop,
            &self.stop_signal,
            #[cfg(windows)]
            &self.pipe_stops,
        );
    }

    pub fn shutdown_and_flush(&self) {
        let already_stopped = self.stop.load(Ordering::Acquire);
        if !already_stopped {
            let _ = self
                .coordinator
                .lock()
                .and_then(|mut core| core.emit(CoreEvent::Shutdown));
        }
        let _ = self
            .coordinator
            .lock()
            .and_then(|mut core| core.flush_for_shutdown());
        self.shutdown();
    }

    #[cfg(test)]
    pub(crate) fn queue_install_result(&self, result: hls_client::update_install::InstallResult) {
        self.presenter_bridge
            .queue_install_result(CoreEvent::UpdateInstallResult {
                latest: result.version,
                status: result.status,
                exit_code: result.exit_code,
                message: result.message,
                install_log: result.install_log,
            });
    }

    #[cfg(test)]
    fn trigger_update_install_shutdown_for_test(&self) {
        spawn_update_install_shutdown(
            self.coordinator.clone(),
            Arc::clone(&self.presenter_bridge),
            Arc::clone(&self.notify),
            Arc::clone(&self.stop),
            Arc::clone(&self.stop_signal),
            #[cfg(windows)]
            Arc::clone(&self.pipe_stops),
        );
    }

    #[cfg(windows)]
    fn start_named_pipe_listener(
        &self,
        pipe_name: String,
    ) -> Result<thread::JoinHandle<Result<(), String>>, String> {
        let stop = self.stop_handle();
        let handler = self.transport_handler();
        let stop_on_startup_failure = self.stop_handle();
        let server = crate::NamedPipeServer::new(pipe_name);
        let pipe_stop = server.stop_handle();
        self.register_pipe_stop_handle(pipe_stop.clone());
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let worker = thread::spawn(move || server.serve_loop_with_ready(stop, handler, ready_tx));
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(worker),
            Ok(Err(error)) => {
                pipe_stop.signal();
                let _ = worker.join();
                Err(format!("bind Core named pipe: {error}"))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                stop_on_startup_failure.store(true, Ordering::SeqCst);
                pipe_stop.signal();
                let _ = worker.join();
                Err("Core named pipe startup timed out".into())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                pipe_stop.signal();
                let _ = worker.join();
                Err("Core named pipe startup thread exited before ready".into())
            }
        }
    }

    pub fn bind_local(
        &self,
    ) -> Result<(std::net::SocketAddr, thread::JoinHandle<Result<(), String>>), String> {
        #[cfg(windows)]
        let pipe_worker = self.start_named_pipe_listener(crate::v7_pipe_name())?;
        if !crate::tcp_loopback_enabled() {
            if self.presenter_bridge.has_install_result_pending()
                && !self.presenter_bridge.has_ui_subscribers()
            {
                self.presenter_bridge.wake(PresenterWakeMode::Workbench);
            }
            #[cfg(windows)]
            {
                let stop = self.stop_handle();
                let stop_signal = Arc::clone(&self.stop_signal);
                let notify = Arc::clone(&self.notify);
                let pipe_stops = Arc::clone(&self.pipe_stops);
                let worker = thread::spawn(move || {
                    let result = pipe_worker
                        .join()
                        .map_err(|_| "Core named pipe listener panicked".to_string())?;
                    stop_event_waiters(&notify, &stop, &stop_signal, &pipe_stops);
                    result
                });
                return Ok((default_core_bind()?, worker));
            }
            #[cfg(not(windows))]
            {
                let stop = self.stop_handle();
                let stop_signal = Arc::clone(&self.stop_signal);
                let notify = Arc::clone(&self.notify);
                let worker = thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    stop_event_waiters(&notify, &stop, &stop_signal);
                    Ok(())
                });
                return Ok((default_core_bind()?, worker));
            }
        }
        let bind = default_core_bind()?;
        // TCP loopback clients deliberately use the same configured endpoint.
        // Falling back to an ephemeral port would make the Core appear healthy
        // while every client keeps retrying the original address.
        let listener = TcpListener::bind(bind).map_err(|error| format!("bind Core: {error}"))?;
        let addr = listener
            .local_addr()
            .map_err(|error| format!("Core local addr: {error}"))?;
        if self.presenter_bridge.has_install_result_pending()
            && !self.presenter_bridge.has_ui_subscribers()
        {
            self.presenter_bridge.wake(PresenterWakeMode::Workbench);
        }
        #[cfg(windows)]
        {
            let tcp_worker = self.serve(listener);
            let pipe_stops = Arc::clone(&self.pipe_stops);
            let worker = thread::spawn(move || {
                let tcp_result = tcp_worker
                    .join()
                    .map_err(|_| "Core TCP listener panicked".to_string())?;
                signal_pipe_stops(&pipe_stops);
                let pipe_result = pipe_worker
                    .join()
                    .map_err(|_| "Core named pipe listener panicked".to_string())?;
                tcp_result.and(pipe_result)
            });
            Ok((addr, worker))
        }
        #[cfg(not(windows))]
        Ok((addr, self.serve(listener)))
    }

    pub fn serve(&self, listener: TcpListener) -> thread::JoinHandle<Result<(), String>> {
        let stop = Arc::clone(&self.stop);
        let stop_signal = Arc::clone(&self.stop_signal);
        let handler = self.transport_handler();
        let notify = Arc::clone(&self.notify);
        #[cfg(windows)]
        let pipe_stops = Arc::clone(&self.pipe_stops);
        thread::spawn(move || {
            let result = serve_tcp_listener(listener, Arc::clone(&stop), handler);
            stop_event_waiters(
                &notify,
                &stop,
                &stop_signal,
                #[cfg(windows)]
                &pipe_stops,
            );
            result
        })
    }

    pub fn handler(&self) -> Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> {
        let handler = self.transport_handler();
        let stop = self.stop_handle();
        let stop_signal = Arc::clone(&self.stop_signal);
        let notify = Arc::clone(&self.notify);
        #[cfg(windows)]
        let pipe_stops = Arc::clone(&self.pipe_stops);
        Arc::new(move |request| {
            let shutdown = matches!(
                request,
                CorePipeRequest::Command {
                    command: CoreCommand::Shutdown,
                    ..
                }
            );
            let response = handler(request);
            if shutdown && matches!(response, CorePipeResponse::Events { .. }) {
                stop_event_waiters(
                    &notify,
                    &stop,
                    &stop_signal,
                    #[cfg(windows)]
                    &pipe_stops,
                );
            }
            response
        })
    }

    pub fn transport_handler(
        &self,
    ) -> Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> {
        let coordinator = self.coordinator.clone();
        let notify = Arc::clone(&self.notify);
        let stop = Arc::clone(&self.stop);
        let stop_signal = Arc::clone(&self.stop_signal);
        #[cfg(windows)]
        let pipe_stops = Arc::clone(&self.pipe_stops);
        let presenter_bridge = Arc::clone(&self.presenter_bridge);
        let subtitles = Arc::clone(&self.subtitles);
        Arc::new(move |request| {
            if matches!(
                &request,
                CorePipeRequest::Command {
                    command: CoreCommand::Shutdown,
                    ..
                }
            ) {
                subtitles.stop_all();
            }
            if let CorePipeRequest::Subtitle {
                request_id,
                request,
            } = request
            {
                return CorePipeResponse::Subtitle {
                    request_id,
                    result: subtitles
                        .dispatch(&coordinator, &request)
                        .unwrap_or_else(|error| serde_json::json!({"ok": false, "error": error})),
                };
            }
            dispatch(
                &coordinator,
                &notify,
                &stop,
                &stop_signal,
                #[cfg(windows)]
                &pipe_stops,
                &presenter_bridge,
                request,
            )
        })
    }
}

fn bootstrap_store(coordinator: &CoreCoordinator) -> Result<(), String> {
    let settings = coordinator.settings()?;
    let (stored_accepted, stored_version) = {
        let core = coordinator.lock()?;
        (
            core.store().setting_bool("legal_terms_accepted", false)?,
            core.store().setting_string("legal_terms_version", "")?,
        )
    };
    if !settings.legal_accepted || !stored_accepted {
        coordinator.set_setting("legal_terms_accepted", serde_json::json!(true))?;
    } else if stored_version != crate::LEGAL_TERMS_VERSION {
        coordinator.set_setting(
            "legal_terms_version",
            serde_json::json!(crate::LEGAL_TERMS_VERSION),
        )?;
    }
    Ok(())
}

fn queue_reply_fits(events: &[crate::EventEnvelope]) -> bool {
    let mut remaining = hls_protocol::V7_PAGE_PAYLOAD_BUDGET;
    for event in events {
        let Ok(bytes) = serde_json::to_vec(event) else {
            return false;
        };
        let Some(next) = remaining.checked_sub(bytes.len() + 1) else {
            return false;
        };
        remaining = next;
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    coordinator: &CoreCoordinator,
    notify: &Arc<(Mutex<u64>, Condvar)>,
    stop: &Arc<AtomicBool>,
    stop_signal: &Arc<(Mutex<bool>, Condvar)>,
    #[cfg(windows)] pipe_stops: &Arc<Mutex<Vec<crate::NamedPipeStopHandle>>>,
    presenter_bridge: &Arc<PresenterBridge>,
    request: CorePipeRequest,
) -> CorePipeResponse {
    match request {
        CorePipeRequest::CastControl {
            request_id,
            session_generation,
            action,
        } => match coordinator.cast_control(session_generation, &action) {
            Ok(events) => CorePipeResponse::Events { request_id, events },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "cast_control_failed".into(),
                message,
            },
        },
        CorePipeRequest::PlayerControl {
            request_id,
            session_generation,
            action,
        } => match coordinator.player_control(session_generation, &action) {
            Ok(events) => CorePipeResponse::Events { request_id, events },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "player_control_failed".into(),
                message,
            },
        },
        CorePipeRequest::PlayerEmbed { request_id, embed } => {
            match coordinator.player_embed(embed) {
                Ok(events) => CorePipeResponse::Events { request_id, events },
                Err(message) => CorePipeResponse::Error {
                    request_id: Some(request_id),
                    code: "player_embed_failed".into(),
                    message,
                },
            }
        }
        CorePipeRequest::Crawl {
            request_id,
            request,
        } => match crate::crawl::dispatch(coordinator, request) {
            Ok(projects) => CorePipeResponse::Crawl {
                request_id,
                projects,
            },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "crawl_failed".into(),
                message,
            },
        },
        CorePipeRequest::PreviewZip { request_id, source } => {
            let result = if crate::http_engine::http_fetch_url_allowed(&source) {
                coordinator
                    .metadata_spec_with_explicit_proxy(&source)
                    .and_then(|(spec, explicit_proxy)| {
                        crate::download_worker::hydrate_replay_headers(&coordinator.core(), spec)
                            .map(|(spec, replay)| (spec, replay, explicit_proxy))
                    })
                    .and_then(|(spec, replay, explicit_proxy)| {
                        coordinator.with_explicit_network_policy(&explicit_proxy, || {
                            crate::with_replay_json(&replay, || {
                                crate::zip_preview::preview(&source, Some(spec))
                            })
                        })
                    })
            } else {
                crate::zip_preview::preview(&source, None)
            };
            match result {
                Ok(preview) => CorePipeResponse::ZipPreview {
                    request_id,
                    preview,
                },
                Err(message) => CorePipeResponse::Error {
                    request_id: Some(request_id),
                    code: "zip_preview_failed".into(),
                    message,
                },
            }
        }
        CorePipeRequest::PlayerThumbnail {
            request_id,
            task_id,
            seconds,
        } => match coordinator.player_thumbnail(&task_id, seconds) {
            Ok(jpeg_base64) => CorePipeResponse::PlayerThumbnail {
                request_id,
                jpeg_base64,
            },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "player_thumbnail_unavailable".into(),
                message,
            },
        },
        CorePipeRequest::Subtitle { request_id, .. } => CorePipeResponse::Error {
            request_id: Some(request_id),
            code: "subtitle_unavailable".into(),
            message: "字幕服务尚未初始化".into(),
        },
        CorePipeRequest::Hello { protocol, version } => {
            if protocol == V7_PROTOCOL_NAME && version == V7_PROTOCOL_VERSION {
                CorePipeResponse::Hello {
                    protocol,
                    version,
                    pid: std::process::id(),
                }
            } else {
                CorePipeResponse::Error {
                    request_id: None,
                    code: "protocol_mismatch".into(),
                    message: "Core protocol mismatch".into(),
                }
            }
        }
        CorePipeRequest::Command {
            request_id,
            command: CoreCommand::UpdateProgress { .. },
        } => CorePipeResponse::Error {
            request_id: Some(request_id),
            code: "internal_command".into(),
            message: "UpdateProgress 只允许 Core 进程内部使用".into(),
        },
        CorePipeRequest::Command {
            request_id,
            command,
        } => {
            let bulk_queue = matches!(
                &command,
                CoreCommand::AssignQueue { .. }
                    | CoreCommand::ReorderQueue { .. }
                    | CoreCommand::PlaceQueue { .. }
                    | CoreCommand::ClearCompleted
            );
            let should_shutdown = matches!(&command, CoreCommand::Shutdown);
            let had_subscribers = should_shutdown && presenter_bridge.has_subscribers();
            match coordinator.dispatch(command) {
                Ok(events) => {
                    if had_subscribers {
                        // Give attached presenters a brief flush window to receive
                        // CoreEvent::Shutdown before stopping the IPC listener.
                        let deadline = std::time::Instant::now() + Duration::from_millis(60);
                        while presenter_bridge.has_subscribers()
                            && std::time::Instant::now() < deadline
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    if events
                        .iter()
                        .any(|item| matches!(item.event, CoreEvent::UpdateInstallStarted { .. }))
                    {
                        spawn_update_install_shutdown(
                            coordinator.clone(),
                            Arc::clone(presenter_bridge),
                            Arc::clone(notify),
                            Arc::clone(stop),
                            Arc::clone(stop_signal),
                            #[cfg(windows)]
                            Arc::clone(pipe_stops),
                        );
                    }
                    // Subscribers receive every committed update through event batches or a snapshot.
                    // A bulk acknowledgement must still fit the protocol frame.
                    let events = if bulk_queue && !queue_reply_fits(&events) {
                        Vec::new()
                    } else {
                        events
                    };
                    CorePipeResponse::Events { request_id, events }
                }
                Err(error) => CorePipeResponse::Error {
                    request_id: Some(request_id),
                    code: "core_command_failed".into(),
                    message: error,
                },
            }
        }
        CorePipeRequest::ListTasks {
            request_id,
            after_task_id,
            limit,
        } => match coordinator.task_page(after_task_id.as_deref(), limit) {
            Ok(page) => CorePipeResponse::TaskPage { request_id, page },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "task_page_failed".into(),
                message,
            },
        },
        CorePipeRequest::WaitEventBatch {
            request_id,
            after_sequence,
            timeout_ms,
        } => match wait_events(
            coordinator,
            notify,
            stop,
            presenter_bridge,
            false,
            after_sequence,
            timeout_ms,
        ) {
            Ok(batch) => CorePipeResponse::EventBatch { request_id, batch },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "events_failed".into(),
                message,
            },
        },
        CorePipeRequest::Snapshot { request_id } => match coordinator.lock() {
            Ok(core) => CorePipeResponse::Snapshot {
                request_id,
                tasks: core.tasks(),
                latest_sequence: core.latest_sequence(),
                browser_connected: core.browser_connected(),
            },
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "snapshot_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::Capabilities { request_id } => CorePipeResponse::Capabilities {
            request_id,
            product_version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: V7_PROTOCOL_VERSION,
            commands: vec![
                "list_tasks_paged",
                "event_batch_resync",
                "player_embed_generation",
                "player_control_generation",
                "preview_zip",
                "crawl_projects",
                "create_task_paused",
                "create_task",
                "import_curl",
                "task_action",
                "open_main",
                "hide_main",
                "workbench_launch_receipt",
                "shutdown",
                "set_setting",
                "accept_handoff",
                "reject_handoff",
                "present_handoff",
                "play_task",
                "cast_task",
                "player_control",
                "reorder_queue",
                "assign_queue",
                "check_update",
                "download_update",
                "install_update",
                "probe_url",
                "discover_cast_devices",
                "cast_to_device",
                "cast_control_generation",
                "share_media",
                "request_media_push",
                "resolve_media_push",
                "open_completed",
                "confirm_power_action",
                "cancel_power_action",
                "clear_completed",
                "save_site_profile",
                "import_paths",
                "export_tasks",
                "place_queue",
                "harvest_page",
                "get_task",
                "get_task_log",
                "refresh_task_request",
                "arm_task_refresh",
                "browser_hello",
                "control_cast",
                "set_default_cookie",
                "set_site_rule_credential",
                "subtitle",
                "player_thumbnail",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            settings: crate::download_worker::PUBLIC_SETTING_KEYS
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
            max_frame_bytes: crate::core_ipc::V7_PIPE_MAX_FRAME as u64,
        },
        CorePipeRequest::WaitEvents {
            request_id,
            after_sequence,
            timeout_ms,
        } => match wait_events(
            coordinator,
            notify,
            stop,
            presenter_bridge,
            true,
            after_sequence,
            timeout_ms,
        ) {
            Ok(batch) if batch.resync_required => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "resync_required".into(),
                message: "事件历史已变化，请重新读取任务快照".into(),
            },
            Ok(batch) => CorePipeResponse::Events {
                request_id,
                events: batch.events,
            },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "events_failed".into(),
                message,
            },
        },
        CorePipeRequest::StoreSetting {
            request_id,
            key,
            value,
        } => match coordinator.set_setting(&key, value) {
            Ok(()) => settings_response(coordinator, request_id),
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "setting_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::StoreSettings { request_id, values } => {
            match coordinator.set_settings(values) {
                Ok(()) => settings_response(coordinator, request_id),
                Err(error) => CorePipeResponse::Error {
                    request_id: Some(request_id),
                    code: "settings_failed".into(),
                    message: error,
                },
            }
        }
        CorePipeRequest::LoadSettings { request_id } => settings_response(coordinator, request_id),
        CorePipeRequest::SetDefaultCookie { request_id, cookie } => {
            match coordinator.set_default_cookie(&cookie) {
                Ok(()) => settings_response(coordinator, request_id),
                Err(error) => CorePipeResponse::Error {
                    request_id: Some(request_id),
                    code: "credential_failed".into(),
                    message: error,
                },
            }
        }
        CorePipeRequest::SetSiteRuleCredential {
            request_id,
            host,
            cookie,
            request_headers,
            clear,
        } => match coordinator.set_site_rule_credential(&host, &cookie, &request_headers, clear) {
            Ok(()) => settings_response(coordinator, request_id),
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "credential_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::StoreCredential {
            request_id,
            credential_ref,
            protected_blob,
            kind,
        } => match coordinator.store_credential(&credential_ref, &protected_blob, &kind) {
            Ok(()) => CorePipeResponse::Credential {
                request_id,
                protected_blob: Some(protected_blob),
            },
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "credential_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::LoadCredential {
            request_id,
            credential_ref,
        } => match coordinator.load_credential(&credential_ref) {
            Ok(protected_blob) => CorePipeResponse::Credential {
                request_id,
                protected_blob,
            },
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "credential_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::DeleteCredential {
            request_id,
            credential_ref,
        } => match coordinator.delete_credential(&credential_ref) {
            Ok(()) => CorePipeResponse::Credential {
                request_id,
                protected_blob: None,
            },
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "credential_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::AdmitHandoff {
            request_id,
            handoff_json,
        } => match coordinator.admit_handoff(&handoff_json) {
            Ok(encoded) => CorePipeResponse::Handoffs {
                request_id,
                items: vec![encoded],
                next: None,
            },
            Err(message) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "handoff_failed".into(),
                message,
            },
        },
        CorePipeRequest::SaveHandoff {
            request_id,
            handoff_id,
            handoff_json,
            status,
            task_id,
            created_at_ms,
        } => match coordinator.save_handoff(
            &handoff_id,
            &handoff_json,
            &status,
            task_id.as_deref(),
            created_at_ms,
        ) {
            Ok(()) => CorePipeResponse::Handoffs {
                request_id,
                // 保存调用只需要持久化回执，不应重传无关历史或让回执超过帧上限。
                items: Vec::new(),
                next: None,
            },
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "handoff_failed".into(),
                message: error,
            },
        },
        CorePipeRequest::LoadHandoffs {
            request_id,
            handoff_id,
            client_request_id,
            pending_only,
            paged,
            after,
        } => match if paged {
            coordinator.query_handoffs_page(
                handoff_id.as_deref(),
                client_request_id.as_deref(),
                pending_only,
                after,
            )
        } else {
            coordinator
                .query_handoffs(
                    handoff_id.as_deref(),
                    client_request_id.as_deref(),
                    pending_only,
                )
                .map(|items| (items, None))
        } {
            Ok((items, next)) => CorePipeResponse::Handoffs {
                request_id,
                items,
                next,
            },
            Err(error) => CorePipeResponse::Error {
                request_id: Some(request_id),
                code: "handoff_failed".into(),
                message: error,
            },
        },
    }
}

fn settings_response(coordinator: &CoreCoordinator, request_id: u64) -> CorePipeResponse {
    match coordinator.settings() {
        Ok(settings) => CorePipeResponse::Settings {
            request_id,
            takeover_enabled: settings.takeover_enabled,
            takeover_minimum_bytes: settings.takeover_minimum_bytes,
            legal_accepted: settings.legal_accepted,
            speed_limit_kib: settings.speed_limit_kib,
            speed_limit_enabled: settings.speed_limit_enabled,
            quick_download_enabled: settings.quick_download_enabled,
            hourly_quota_mib: settings.hourly_quota_mib,
            schedule_enabled: settings.schedule_enabled,
            schedule_start: settings.schedule_start,
            schedule_end: settings.schedule_end,
            schedule_kib: settings.schedule_kib,
            auto_category: settings.auto_category,
            category_dir_media: settings.category_dirs.media,
            category_dir_program: settings.category_dirs.program,
            category_dir_archive: settings.category_dirs.archive,
            category_dir_other: settings.category_dirs.other,
            queue_max: settings.queue_max,
            queue_profiles: settings.queue_profiles,
            site_rules: settings.site_rules,
            av_scan_enabled: settings.av_scan_enabled,
            av_scan_command: settings.av_scan_command,
            download_dir: settings.download_dir,
            temp_dir: settings.temp_dir,
            default_concurrency: settings.default_concurrency,
            proxy_url: settings.proxy_url,
            ffmpeg_path: settings.ffmpeg_path,
            clipboard_watch: settings.clipboard_watch,
            completion_sound_enabled: settings.completion_sound_enabled,
            progress_window_enabled: settings.progress_window_enabled,
            complete_popup_enabled: settings.complete_popup_enabled,
            open_folder_on_complete: settings.open_folder_on_complete,
            resume_interrupted: settings.resume_interrupted,
            auto_retry_max: settings.auto_retry_max,
            existing_file_policy: settings.existing_file_policy,
            live_record_max_minutes: settings.live_record_max_minutes,
            download_subtitles: settings.download_subtitles,
            skip_ad_segments: settings.skip_ad_segments,
            hls_remux_ts_to_mp4: settings.hls_remux_ts_to_mp4,
            keep_temp_files: settings.keep_temp_files,
            default_user_agent: settings.default_user_agent,
            tvbox_endpoint: settings.tvbox_endpoint,
            theme_mode: settings.theme_mode,
            allow_duplicate: settings.allow_duplicate,
            queue_auto_start_enabled: settings.queue_auto_start_enabled,
            queue_auto_start_time: settings.queue_auto_start_time,
            queue_auto_stop_enabled: settings.queue_auto_stop_enabled,
            queue_auto_stop_time: settings.queue_auto_stop_time,
            default_referer: settings.default_referer,
            default_origin: settings.default_origin,
            allowed_hosts: settings.allowed_hosts,
            http_chunk_size_mb: settings.http_chunk_size_mb,
            completion_power_action: settings.completion_power_action,
            start_on_login: settings.start_on_login,
            queue_active_days: settings.queue_active_days,
            proxy_mode: settings.proxy_mode,
            proxy_bypass: settings.proxy_bypass,
            legal_terms_version: settings.legal_terms_version,
            reduce_motion: settings.reduce_motion,
            harvest_minimum_bytes: settings.harvest_minimum_bytes,
            av_scan_fail_on_threat: settings.av_scan_fail_on_threat,
            preferred_cast_device_id: settings.preferred_cast_device_id,
            task_sort: settings.task_sort,
            default_cookie_configured: coordinator.default_cookie_configured().unwrap_or(false),
        },
        Err(error) => CorePipeResponse::Error {
            request_id: Some(request_id),
            code: "settings_failed".into(),
            message: error,
        },
    }
}

#[cfg(windows)]
fn signal_pipe_stops(pipe_stops: &Mutex<Vec<crate::NamedPipeStopHandle>>) {
    if let Ok(stops) = pipe_stops.lock() {
        for handle in stops.iter() {
            handle.signal();
        }
    }
}

fn stop_event_waiters(
    notify: &Arc<(Mutex<u64>, Condvar)>,
    stop: &AtomicBool,
    stop_signal: &Arc<(Mutex<bool>, Condvar)>,
    #[cfg(windows)] pipe_stops: &Mutex<Vec<crate::NamedPipeStopHandle>>,
) {
    {
        let _guard = notify.0.lock();
        stop.store(true, Ordering::SeqCst);
        notify.1.notify_all();
    }
    if let Ok(mut stopped) = stop_signal.0.lock() {
        *stopped = true;
        stop_signal.1.notify_all();
    }
    #[cfg(windows)]
    signal_pipe_stops(pipe_stops);
}

fn spawn_update_install_shutdown(
    coordinator: CoreCoordinator,
    presenter_bridge: Arc<PresenterBridge>,
    notify: Arc<(Mutex<u64>, Condvar)>,
    stop: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    #[cfg(windows)] pipe_stops: Arc<Mutex<Vec<crate::NamedPipeStopHandle>>>,
) {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        let had_ui = presenter_bridge.has_ui_subscribers();
        let _ = coordinator
            .lock()
            .and_then(|mut core| core.emit(CoreEvent::Shutdown));
        if had_ui {
            let deadline = std::time::Instant::now() + Duration::from_millis(350);
            while presenter_bridge.has_ui_subscribers() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = coordinator
            .lock()
            .and_then(|mut core| core.flush_for_shutdown());
        stop_event_waiters(
            &notify,
            &stop,
            &stop_signal,
            #[cfg(windows)]
            &pipe_stops,
        );
    });
}

fn flush_pending_presenter_events(
    coordinator: &CoreCoordinator,
    presenter_bridge: &PresenterBridge,
) -> Result<(), String> {
    let pending = presenter_bridge.take_ready_events();
    if pending.is_empty() {
        return Ok(());
    }
    let mut core = coordinator.lock()?;
    for event in pending {
        let _ = core.emit(event)?;
    }
    Ok(())
}

fn deliver_clipboard_offer(
    coordinator: &CoreCoordinator,
    presenter_bridge: &PresenterBridge,
    urls: Vec<String>,
) {
    if urls.is_empty() {
        return;
    }
    if presenter_bridge.has_ui_subscribers() {
        let _ = coordinator
            .lock()
            .and_then(|mut core| core.emit(CoreEvent::ClipboardOffer { urls }));
    } else {
        presenter_bridge.queue_clipboard_offer(urls, Duration::from_secs(30));
        presenter_bridge.wake(PresenterWakeMode::BackgroundToast);
    }
}

fn wait_events(
    coordinator: &CoreCoordinator,
    notify: &Arc<(Mutex<u64>, Condvar)>,
    stop: &AtomicBool,
    presenter_bridge: &Arc<PresenterBridge>,
    flush_ui_queue: bool,
    after_sequence: u64,
    timeout_ms: u64,
) -> Result<hls_protocol::EventBatch, String> {
    let _subscriber = presenter_bridge.enter_subscriber(flush_ui_queue);
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms.clamp(1, 60_000));
    loop {
        if flush_ui_queue {
            flush_pending_presenter_events(coordinator, presenter_bridge)?;
        }
        // 不能持有通知锁读取 Core：提交事件的锁顺序是 Core → 通知锁。
        let observed = match notify.0.lock() {
            Ok(sequence) => *sequence,
            Err(_) => return Err("事件通知锁不可用".into()),
        };
        let batch = coordinator.lock()?.event_batch_after(after_sequence)?;
        if batch.resync_required || !batch.events.is_empty() {
            return Ok(batch);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(batch);
        }
        let (lock, condvar) = notify.as_ref();
        let Ok(guard) = lock.lock() else {
            return Ok(batch);
        };
        if stop.load(Ordering::SeqCst) {
            return Ok(batch);
        }
        // 查询和等待之间若有提交，直接重查，避免丢失唤醒。
        if *guard != observed {
            continue;
        }
        let _ = condvar.wait_timeout(guard, remaining);
    }
}

fn spawn_clipboard_watch(
    coordinator: CoreCoordinator,
    presenter_bridge: Arc<PresenterBridge>,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut previous = String::new();
        while !stop.load(Ordering::SeqCst) {
            let enabled = coordinator
                .settings()
                .map(|settings| settings.clipboard_watch && settings.legal_accepted)
                .unwrap_or(false);
            if enabled {
                if let Some(text) = crate::read_clipboard() {
                    if text != previous {
                        previous = text.clone();
                        let urls = crate::clipboard_download_urls(&text);
                        if !urls.is_empty() {
                            deliver_clipboard_offer(&coordinator, &presenter_bridge, urls);
                        }
                    }
                }
            } else {
                previous.clear();
            }
            thread::sleep(Duration::from_millis(750));
        }
    });
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct QueueSchedulerLatch {
    last_start: Option<(u32, String)>,
    last_stop: Option<(u32, String)>,
}

impl QueueSchedulerLatch {
    /// Evaluates edge-triggered global auto-stop / auto-start transitions for `(day_stamp, hhmm)`.
    /// Returns `(stop_due, start_due)`.
    fn step(
        &mut self,
        (day_stamp, hhmm): (u32, &str),
        weekday_ok: bool,
        auto_start_enabled: bool,
        auto_start_time: &str,
        auto_stop_enabled: bool,
        auto_stop_time: &str,
    ) -> (bool, bool) {
        if !auto_stop_enabled || auto_stop_time.is_empty() {
            self.last_stop = None;
        }
        if !auto_start_enabled || auto_start_time.is_empty() {
            self.last_start = None;
        }
        if !weekday_ok || hhmm.is_empty() {
            return (false, false);
        }
        let key = (day_stamp, hhmm.to_string());
        let stop_due = auto_stop_enabled
            && !auto_stop_time.is_empty()
            && hhmm == auto_stop_time
            && self.last_stop.as_ref() != Some(&key);
        if stop_due {
            self.last_stop = Some(key.clone());
        }
        let start_due = auto_start_enabled
            && !auto_start_time.is_empty()
            && hhmm == auto_start_time
            && self.last_start.as_ref() != Some(&key);
        if start_due {
            self.last_start = Some(key);
        }
        (stop_due, start_due)
    }
}

fn spawn_queue_scheduler(coordinator: CoreCoordinator, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut latch = QueueSchedulerLatch::default();
        while !stop.load(Ordering::SeqCst) {
            if let Ok(settings) = coordinator.settings() {
                let any_queue_schedule = settings.queue_profiles.iter().any(|profile| {
                    profile.schedule_enabled
                        || (!profile.active_days.trim().is_empty()
                            && profile.active_days.trim() != "1,2,3,4,5,6,7")
                });
                let any_global_schedule =
                    settings.queue_auto_start_enabled || settings.queue_auto_stop_enabled;
                if !settings.queue_auto_stop_enabled {
                    latch.last_stop = None;
                }
                if !settings.queue_auto_start_enabled {
                    latch.last_start = None;
                }
                let (has_active, has_queued) =
                    coordinator.scheduler_task_flags().unwrap_or((false, false));
                if has_active || has_queued || any_global_schedule || any_queue_schedule {
                    if has_active {
                        // 每秒复用暂停控制，保存独立任务和定时队列失去窗口时的断点。
                        let _ = coordinator.pause_tasks_outside_schedule();
                    }
                    if any_global_schedule || has_queued {
                        let (global_stop_due, global_start_due) = if any_global_schedule {
                            let (day_stamp, hhmm) = crate::net_policy::local_day_stamp_and_hhmm();
                            let weekday_ok =
                                crate::net_policy::weekday_allowed(&settings.queue_active_days);
                            latch.step(
                                (day_stamp, &hhmm),
                                weekday_ok,
                                settings.queue_auto_start_enabled,
                                &settings.queue_auto_start_time,
                                settings.queue_auto_stop_enabled,
                                &settings.queue_auto_stop_time,
                            )
                        } else {
                            (false, false)
                        };
                        if global_stop_due && (has_active || has_queued) {
                            let _ = coordinator.pause_tasks_for_schedule();
                        }
                        if global_start_due {
                            let _ = coordinator.resume_schedule_paused_tasks();
                        }
                        if has_queued || global_start_due {
                            let queue_start_due = global_start_due || any_queue_schedule;
                            // 独立任务的开始时间不依赖队列定时开关；仅释放已设开始时间的任务。
                            let _ = coordinator.start_next_queued(!queue_start_due);
                        }
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(test)]
mod tests;
