#![cfg_attr(
    all(windows, not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]
#![cfg_attr(not(test), warn(clippy::undocumented_unsafe_blocks))]

#[allow(clippy::unwrap_used)]
mod slint_generated {
    slint::include_modules!();
}
pub use slint_generated::*;
mod presenter;
use presenter::*;
mod activation;
mod cast_tools;
mod core_feedback;
mod file_dialogs;
mod media_controller;
mod player_subtitles;
mod native_window;
#[cfg(any(test, feature = "visual-fixtures"))]
mod offscreen;
mod queue_editor;
mod resource_tools;
mod service_settings;
mod settings_editor;
mod site_rules;
mod speed_stats;
mod system_tools;
mod table_layout;
mod target_check;
mod task_list;
mod theme;
mod wildcard;
#[cfg(test)]
mod wiring_tests;
mod workbench;

use hls_client::{
    claim_v7_presenter_instance, completion_sound, download_category, install_root,
    is_already_running_error, os_reduce_motion, spawn_core, CoreCommand, CoreEvent, CoreIpcClient,
    CorePipeRequest, CorePipeResponse, EventEnvelope, ResourceKind, ResourceOffer, TaskSnapshot,
};
use serde::Deserialize;
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::io::Write;
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

// User-visible titles; native window operations use the actual component HWND.
mod window_titles {
    pub const CONFIRM: &str = "确认下载";
    pub const COMPLETE: &str = "下载完成";
}

use window_titles::{COMPLETE, CONFIRM};

const PROGRESS_HUD_WIDTH: f32 = 380.0;
const PROGRESS_HUD_COMPACT_HEIGHT: f32 = 140.0;
const PROGRESS_HUD_EXPANDED_HEIGHT: f32 = 290.0;
const PROGRESS_SPEED_HISTORY_LIMIT: usize = 40;

// GUI 的 stderr 通常不可见，先落盘崩溃现场。
fn install_panic_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_secs())
            .unwrap_or(0);
        let text = format!("hls-v7-presenter panic (unix {}):\n{info}\n", seconds);
        let path = env::temp_dir().join("hls-downloader-presenter-crash.log");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = file.write_all(text.as_bytes());
        }
        previous(info);
    }));
}

fn main() -> std::process::ExitCode {
    install_panic_log();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let message = error.to_string();
            let _ = writeln!(std::io::stderr(), "{message}");
            if !env::args_os().any(|arg| {
                arg == "--self-test" || arg == "--lock-test" || arg == "--visual-fixture"
            }) {
                // 图形后端初始化失败等早于工作台创建的错误，也要告诉等待中的插件
                // “工作台启动失败”，否则插件只能等到超时。必须同步发送：进程随即退出。
                if let Some(launch_id) = hls_client::workbench_launch_id() {
                    hls_client::report_workbench_launch(launch_id, "main_failed");
                }
                report_startup_error(&message);
            }
            std::process::ExitCode::FAILURE
        }
    }
}

fn report_startup_error(error: &str) {
    // Launcher disconnects stderr. Keep one bounded local startup record and
    // show the failure even when the Slint backend cannot create any window.
    let error: String = error.chars().take(4096).collect();
    let log = hls_client::default_v7_database_path()
        .with_file_name("logs")
        .join("presenter-startup.json");
    let record = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "timestamp_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
        "error": error,
    });
    let logged = log.parent().is_some_and(|directory| {
        std::fs::create_dir_all(directory)
            .and_then(|_| std::fs::write(&log, record.to_string()))
            .is_ok()
    });
    #[cfg(windows)]
    // SAFETY: `title` and `message` are valid NUL-terminated UTF-16 buffers outliving the
    // synchronous `MessageBoxW` call, and a null owner HWND creates a standalone error dialog.
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let title: Vec<u16> = "HLS Downloader\0".encode_utf16().collect();
        let mut message = format!("无法打开 HLS Downloader。\n\n{error}");
        if logged {
            message.push_str(&format!("\n\n启动日志：{}", log.display()));
        }
        let message: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
    #[cfg(not(windows))]
    let _ = logged;
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    native_window::initialize_app_id();
    let args: Vec<String> = env::args().collect();
    #[cfg(feature = "visual-fixtures")]
    if let Some(kind) = args
        .windows(2)
        .find(|pair| pair[0] == "--visual-fixture")
        .map(|pair| pair[1].as_str())
    {
        if let Some(platform) = offscreen::OffscreenPlatform::from_env() {
            slint::platform::set_platform(Box::new(platform))
                .map_err(|error| format!("offscreen renderer: {error}"))?;
        }
        return run_visual_fixture(kind, args.iter().any(|arg| arg == "--dark"));
    }
    // 确认弹窗必须在沙盒、远程桌面和无 OpenGL 驱动的电脑上正常显示。
    #[cfg(windows)]
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(native_window::configure_window_attributes)
        .with_winit_custom_application_handler(native_window::FullscreenDpiHandler)
        .select()?;
    if args.iter().any(|arg| arg == "--self-test") {
        let confirm = ConfirmWindow::new()?;
        confirm.on_move_window({
            let weak = confirm.as_weak();
            move |dx, dy| {
                if let Some(item) = weak.upgrade() {
                    move_window(item.window(), dx, dy);
                }
            }
        });
        confirm.set_window_title(CONFIRM.into());
        confirm.hide()?;
        attach_parent_console();
        let mut stdout = std::io::stdout();
        let _ = writeln!(stdout, "hls-v7-presenter/1 ok");
        let _ = stdout.flush();
        return Ok(());
    }
    let lock_test = args.iter().any(|arg| arg == "--lock-test");
    if let Err(error) = claim_v7_presenter_instance() {
        if is_already_running_error(&error) && !lock_test {
            if args.iter().any(|arg| arg == "--workbench") {
                hls_client::clear_user_shutdown();
                activation::forward_workbench(hls_client::workbench_launch_id())?;
            }
            return Ok(());
        }
        return Err(error.into());
    }
    if lock_test {
        thread::sleep(Duration::from_secs(1));
        return Ok(());
    }
    let activation = activation::ActivationServer::start()?;

    let mut initial_client = connect_or_start_core()?;
    let (initial_tasks, initial_sequence, initial_browser_connected) =
        initial_client.snapshot_state_with_browser()?;
    let (initial_pending, initial_task_variants, initial_recent_quick_tasks) =
        load_handoff_state_with_recent_quick(&mut initial_client, current_unix_ms());
    let settings = initial_client.load_settings().ok();
    let presenter_settings = Arc::new(Mutex::new(PresenterSettings::from_response(
        settings.as_ref(),
    )));
    let known_tasks = Arc::new(Mutex::new(KnownTasks::from_snapshot(
        initial_tasks,
        initial_sequence,
    )));
    let known_task_variants = Arc::new(Mutex::new(initial_task_variants));
    let runtime_settings = Rc::new(RefCell::new(PresenterRuntimeSettings::from_response(
        settings.as_ref(),
    )));
    let initial_runtime = *runtime_settings.borrow();

    let confirm = ConfirmWindow::new()?;
    confirm.on_move_window({
        let weak = confirm.as_weak();
        move |dx, dy| {
            if let Some(item) = weak.upgrade() {
                move_window(item.window(), dx, dy);
            }
        }
    });
    let progress_user_moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress = ProgressWindow::new()?;
    progress.on_move_window({
        let weak = progress.as_weak();
        let moved = Arc::clone(&progress_user_moved);
        move |dx, dy| {
            moved.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(item) = weak.upgrade() {
                move_window(item.window(), dx, dy);
            }
        }
    });
    let complete = CompleteWindow::new()?;
    complete.on_move_window({
        let weak = complete.as_weak();
        move |dx, dy| {
            if let Some(item) = weak.upgrade() {
                move_window(item.window(), dx, dy);
            }
        }
    });
    correct_native_click_position(confirm.window());
    correct_native_click_position(progress.window());
    correct_native_click_position(complete.window());
    confirm.set_window_title(CONFIRM.into());
    complete.set_window_title(COMPLETE.into());
    confirm.hide()?;
    progress.hide()?;
    complete.hide()?;
    apply_runtime_settings(&confirm, &progress, &complete, initial_runtime);
    let hud_action_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (complete_results_tx, complete_results_rx) = mpsc::channel::<CompleteCommandResult>();
    // 跟随系统主题：系统切换浅色/深色时才重新解析，不再定时读注册表。
    native_window::on_system_theme_changed({
        let settings = Rc::clone(&runtime_settings);
        let confirm = confirm.as_weak();
        let progress = progress.as_weak();
        let complete = complete.as_weak();
        move || {
            let mut settings = settings.borrow_mut();
            let dark = settings.theme_mode.is_dark();
            if settings.dark != dark {
                settings.dark = dark;
                if let (Some(confirm), Some(progress), Some(complete)) =
                    (confirm.upgrade(), progress.upgrade(), complete.upgrade())
                {
                    apply_runtime_settings(&confirm, &progress, &complete, *settings);
                }
            }
        }
    });

    let (settings_reload, settings_requests) = mpsc::channel::<()>();
    let (settings_tx, settings_responses) = mpsc::channel();
    thread::spawn({
        let confirm = confirm.as_weak();
        move || {
            let mut reload = SettingsReload {
                client: Some(initial_client),
                last_request: std::time::Instant::now(),
            };
            while settings_requests.recv().is_ok() {
                while settings_requests.try_recv().is_ok() {}
                if let Some(response) = reload.reload(
                    std::time::Instant::now(),
                    CoreIpcClient::connect,
                    CoreIpcClient::load_settings,
                ) {
                    if settings_tx.send(response).is_err()
                        || confirm
                            .upgrade_in_event_loop(|ui| ui.invoke_core_events_ready())
                            .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    let workbench = Rc::new(RefCell::new(None::<Rc<workbench::Workbench>>));
    let ui_sequence = Rc::new(std::cell::Cell::new(initial_sequence));
    let native_workbench = Rc::new(std::cell::Cell::new(true));
    let core_online = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let core_revive_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let disk_space_probe = ConfirmDiskSpaceProbe::new_for_window(confirm.as_weak());
    let browser_connected = Arc::new(std::sync::atomic::AtomicBool::new(
        initial_browser_connected,
    ));
    confirm.on_open_workbench({
        let workbench = Rc::clone(&workbench);
        let known_tasks = Arc::clone(&known_tasks);
        let runtime_settings = Rc::clone(&runtime_settings);
        let ui_sequence = Rc::clone(&ui_sequence);
        let native_workbench = Rc::clone(&native_workbench);
        let core_online = Arc::clone(&core_online);
        let core_revive_in_flight = Arc::clone(&core_revive_in_flight);
        let browser_connected = Arc::clone(&browser_connected);
        let confirm_weak = confirm.as_weak();
        move |explicit_native, launch_id: slint::SharedString| {
            let launch_id = (!launch_id.is_empty()).then(|| launch_id.to_string());
            if explicit_native {
                native_workbench.set(true);
            }
            if workbench.borrow().is_none() {
                let tasks = known_tasks
                    .lock()
                    .map(|tasks| tasks.tasks().to_vec())
                    .unwrap_or_default();
                let settings = *runtime_settings.borrow();
                match workbench::Workbench::new(
                    tasks,
                    ui_sequence.get(),
                    browser_connected.load(std::sync::atomic::Ordering::Relaxed),
                    settings.dark,
                    settings.reduce_motion,
                ) {
                    Ok(window) => {
                        window.set_engine_online(
                            core_online.load(std::sync::atomic::Ordering::Acquire),
                        );
                        let owner = Rc::downgrade(&workbench);
                        window.window.on_request_close(move || {
                            let owner = owner.clone();
                            // Drop the controller after its close/IPC callback
                            // returns, so no live RefCell borrow is invalidated.
                            Timer::single_shot(Duration::from_millis(1), move || {
                                if let Some(owner) = owner.upgrade() {
                                    let release = owner
                                        .borrow()
                                        .as_ref()
                                        .is_some_and(|window| window.ready_to_release());
                                    if release {
                                        owner.borrow_mut().take();
                                        trace("native workbench released");
                                    }
                                }
                            });
                        });
                        *workbench.borrow_mut() = Some(window);
                        trace("native workbench created");
                    }
                    Err(error) => {
                        trace(&format!("workbench creation failed: {error}"));
                        workbench::report_ui_ready(launch_id, "main_failed");
                        report_startup_error(&error.to_string());
                        return;
                    }
                }
            } else if let Some(window) = workbench.borrow().as_ref() {
                window.set_engine_online(core_online.load(std::sync::atomic::Ordering::Acquire));
            }
            let show_error = workbench
                .borrow()
                .as_ref()
                .and_then(|window| window.show_for_launch(launch_id.clone()).err());
            if let Some(error) = show_error {
                workbench::report_ui_ready(launch_id, "main_failed");
                report_startup_error(&error.to_string());
                return;
            }
            let revive_launch_id = launch_id;
            let notice_target = confirm_weak.clone();
            maybe_revive_offline_core(
                explicit_native,
                &core_online,
                &core_revive_in_flight,
                hls_client::is_user_shutdown_active,
                move || {
                    let mut client = connect_or_start_core()?;
                    if let Some(launch_id) = revive_launch_id {
                        let _ = client.command(CoreCommand::UiReady {
                            launch_id,
                            surface: "main".into(),
                        });
                    }
                    Ok(())
                },
                move |result| {
                    if let Err(error) = result {
                        trace(&format!("core auto-revive failed: {error}"));
                        let _ = notice_target.upgrade_in_event_loop(move |ui| {
                            ui.invoke_notice(error.into());
                        });
                    }
                },
            );
        }
    });
    let active_hud = Arc::new(Mutex::new(ActiveTaskHud::default()));
    let rendered_hud_task = Arc::new(Mutex::new(None::<String>));
    let complete_shown_at = Rc::new(std::cell::Cell::new(None::<std::time::Instant>));
    let processing_timer = Timer::default();
    processing_timer.start(TimerMode::Repeated, Duration::from_secs(1), {
        let active_hud = Arc::clone(&active_hud);
        let complete_shown_at = Rc::clone(&complete_shown_at);
        let progress = progress.as_weak();
        let complete = complete.as_weak();
        move || {
            if let Some(complete_item) = complete.upgrade() {
                if complete_item.window().is_visible() {
                    let now = std::time::Instant::now();
                    if should_hold_complete_toast(
                        complete_item.get_action_busy(),
                        complete_item.get_power_seconds(),
                        complete_item.get_power_hint().as_str(),
                        native_window::is_cursor_inside(complete_item.window()),
                    ) {
                        complete_shown_at.set(Some(now));
                    } else if let Some(shown_at) = complete_shown_at.get() {
                        if now.saturating_duration_since(shown_at) >= COMPLETE_AUTO_DISMISS_DURATION
                        {
                            complete_shown_at.set(None);
                            let _ = complete_item.hide();
                        }
                    } else {
                        complete_shown_at.set(Some(now));
                    }
                } else if complete_shown_at.get().is_some() {
                    complete_shown_at.set(None);
                }
            }
            let Some(item) = progress.upgrade() else {
                return;
            };
            if item.get_hidden_by_user() || !item.window().is_visible() {
                return;
            }
            let update = active_hud.lock().ok().and_then(|hud| {
                let snapshot = hud.current_snapshot()?;
                if !is_processing_status(&snapshot.status) {
                    return None;
                }
                let elapsed =
                    hud.processing_elapsed_secs(&snapshot.task_id, std::time::Instant::now());
                Some(format_progress_status_line(&snapshot, elapsed))
            });
            if let Some(line) = update {
                if item.get_status_line().as_str() != line {
                    item.set_status_line(line.into());
                    item.window().request_redraw();
                }
            }
        }
    });
    confirm.on_core_connection_changed({
        let workbench = Rc::clone(&workbench);
        let core_online = Arc::clone(&core_online);
        move |online| {
            core_online.store(online, std::sync::atomic::Ordering::Relaxed);
            if let Some(window) = workbench.borrow().as_ref() {
                window.set_engine_online(online);
            }
        }
    });
    confirm.on_core_resynced({
        let settings_reload = settings_reload.clone();
        let workbench = Rc::clone(&workbench);
        let known_tasks = Arc::clone(&known_tasks);
        let presenter_settings = Arc::clone(&presenter_settings);
        let ui_sequence = Rc::clone(&ui_sequence);
        let active_hud = Arc::clone(&active_hud);
        let rendered_hud_task = Arc::clone(&rendered_hud_task);
        let hud_action_gen = Arc::clone(&hud_action_gen);
        let runtime_settings = Rc::clone(&runtime_settings);
        let core_online = Arc::clone(&core_online);
        let browser_connected = Arc::clone(&browser_connected);
        let progress_user_moved = Arc::clone(&progress_user_moved);
        let progress = progress.as_weak();
        move |sequence| {
            core_online.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = settings_reload.send(());
            let sequence = sequence.parse().unwrap_or_default();
            ui_sequence.set(sequence);
            let tasks = known_tasks
                .lock()
                .map(|tasks| tasks.tasks().to_vec())
                .unwrap_or_default();
            if let Some(window) = workbench.borrow().as_ref() {
                window.set_engine_online(true);
                window.set_browser_connected(
                    browser_connected.load(std::sync::atomic::Ordering::Relaxed),
                );
                window.replace(tasks.clone(), sequence);
            }
            let fallback_dir = presenter_settings
                .lock()
                .map(|settings| settings.download_dir.clone())
                .unwrap_or_default();
            let current_workbench = workbench.borrow().clone();
            resync_progress_hud(
                &progress,
                *runtime_settings.borrow(),
                current_workbench.as_ref(),
                &tasks,
                &fallback_dir,
                &active_hud,
                &rendered_hud_task,
                &hud_action_gen,
                Some(&progress_user_moved),
            );
        }
    });
    thread::spawn({
        let confirm = confirm.as_weak();
        move || {
            while let Ok(launch_id) = activation.requests.recv() {
                if confirm
                    .upgrade_in_event_loop(move |item| {
                        item.invoke_open_workbench(true, launch_id.unwrap_or_default().into())
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    let pending = Arc::new(Mutex::new(initial_pending));
    let active_handoff = Arc::new(Mutex::new(None::<String>));
    let claiming_handoff = Arc::new(Mutex::new(None::<String>));
    let quick_failed = Arc::new(Mutex::new(HashSet::<String>::new()));
    let (offer_worker_tx, offer_worker_rx) = mpsc::channel::<OfferPresentJob>();
    let is_workbench_launch = args.iter().any(|arg| arg == "--workbench");
    let offer_state = EventLoopState {
        pending: Arc::clone(&pending),
        active_handoff: Arc::clone(&active_handoff),
        claiming_handoff: Arc::clone(&claiming_handoff),
        offer_worker: offer_worker_tx,
        presenter_settings: Arc::clone(&presenter_settings),
        known_tasks: Arc::clone(&known_tasks),
        known_task_variants: Arc::clone(&known_task_variants),
        quick_failed: Arc::clone(&quick_failed),
        confirm_dir_overridden: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        core_online: Arc::clone(&core_online),
        core_revive_in_flight: Arc::clone(&core_revive_in_flight),
        disk_space_probe: disk_space_probe.clone(),
        browser_connected: Arc::clone(&browser_connected),
        allow_cold_quick_hud: !is_workbench_launch,
    };
    spawn_offer_present_worker_with_rx(offer_worker_rx, default_offer_present_executor(), {
        let confirm = confirm.as_weak();
        let state = offer_state.clone();
        move |outcome| {
            let window = confirm.clone();
            let state = state.clone();
            slint::invoke_from_event_loop(move || {
                apply_offer_present_outcome(&window, &state, outcome);
            })
            .is_ok()
        }
    });
    let completed_task = Rc::new(RefCell::new(None::<String>));
    let completed_notified = Rc::new(RefCell::new(
        known_tasks
            .lock()
            .map(|tasks| already_completed_task_ids(tasks.tasks(), &initial_recent_quick_tasks))
            .unwrap_or_default(),
    ));

    progress.on_command({
        let active_hud = Arc::clone(&active_hud);
        let rendered_hud_task = Arc::clone(&rendered_hud_task);
        let hud_action_gen = Arc::clone(&hud_action_gen);
        let presenter_settings = Arc::clone(&presenter_settings);
        let runtime_settings = Rc::clone(&runtime_settings);
        let workbench = Rc::clone(&workbench);
        let progress_user_moved = Arc::clone(&progress_user_moved);
        let confirm = confirm.as_weak();
        let window = progress.as_weak();
        move |command| {
            let action = command.to_string();
            trace(&format!("progress command: {action}"));
            match action.as_str() {
                "hide_progress" => {
                    let remaining = active_hud
                        .lock()
                        .ok()
                        .and_then(|mut hud| hud.dismiss_paused());
                    if remaining.is_none() {
                        clear_progress_hud_task_state(&rendered_hud_task, &hud_action_gen);
                    }
                    if let Some(item) = window.upgrade() {
                        item.set_hidden_by_user(true);
                        let _ = item.hide();
                    }
                }
                "dismiss_failed" => {
                    let (next, position, processing_elapsed) = active_hud
                        .lock()
                        .map(|mut hud| {
                            let next = hud.dismiss_current_failed();
                            let pos = hud.task_position();
                            let elapsed = next.as_ref().and_then(|task| {
                                hud.processing_elapsed_secs(
                                    &task.task_id,
                                    std::time::Instant::now(),
                                )
                            });
                            (next, pos, elapsed)
                        })
                        .unwrap_or((None, (0, 0), None));
                    match next {
                        Some(snapshot) => {
                            let fallback_dir = presenter_settings
                                .lock()
                                .map(|settings| settings.download_dir.clone())
                                .unwrap_or_default();
                            reset_progress_action_for_new_task(
                                &window,
                                &rendered_hud_task,
                                &hud_action_gen,
                                &snapshot.task_id,
                            );
                            let current_workbench = workbench.borrow().clone();
                            render_progress_hud(
                                &window,
                                runtime_settings_for_workbench(
                                    *runtime_settings.borrow(),
                                    current_workbench.as_ref(),
                                ),
                                &snapshot,
                                position,
                                &fallback_dir,
                                processing_elapsed,
                                Some(&progress_user_moved),
                            );
                        }
                        None => {
                            clear_progress_hud_task_state(&rendered_hud_task, &hud_action_gen);
                            if let Some(item) = window.upgrade() {
                                item.set_action_busy(false);
                                item.set_action_error(false);
                                item.set_action_text("".into());
                                item.set_failed(false);
                                let _ = item.hide();
                            }
                        }
                    }
                }
                "toggle_expand" => {
                    if let Some(item) = window.upgrade() {
                        let next = !item.get_expanded();
                        resize_progress_window(&item, next);
                    }
                }
                "prev_task" | "next_task" => {
                    let delta = if action == "prev_task" { -1 } else { 1 };
                    let (selected, position, processing_elapsed) = active_hud
                        .lock()
                        .map(|mut hud| {
                            let next = hud.cycle(delta);
                            let pos = hud.task_position();
                            let elapsed = next.as_ref().and_then(|task| {
                                hud.processing_elapsed_secs(
                                    &task.task_id,
                                    std::time::Instant::now(),
                                )
                            });
                            (next, pos, elapsed)
                        })
                        .unwrap_or((None, (0, 0), None));
                    if let Some(snapshot) = selected {
                        let fallback_dir = presenter_settings
                            .lock()
                            .map(|settings| settings.download_dir.clone())
                            .unwrap_or_default();
                        reset_progress_action_for_new_task(
                            &window,
                            &rendered_hud_task,
                            &hud_action_gen,
                            &snapshot.task_id,
                        );
                        let current_workbench = workbench.borrow().clone();
                        render_progress_hud(
                            &window,
                            runtime_settings_for_workbench(
                                *runtime_settings.borrow(),
                                current_workbench.as_ref(),
                            ),
                            &snapshot,
                            position,
                            &fallback_dir,
                            processing_elapsed,
                            Some(&progress_user_moved),
                        );
                    }
                }
                "open_workbench" | "main" => {
                    let task_id = active_hud.lock().ok().and_then(|hud| hud.primary_task_id());
                    if let Some(confirm_win) = confirm.upgrade() {
                        confirm_win.invoke_open_workbench(true, "".into());
                    }
                    if let Some(task_id) = task_id {
                        let current = workbench.borrow().clone();
                        if let Some(wb) = current.as_ref() {
                            wb.window
                                .invoke_action(format!("focus_task:{task_id}").into());
                        }
                    }
                }
                "open_folder" => {
                    let fallback_dir = presenter_settings
                        .lock()
                        .map(|settings| settings.download_dir.clone())
                        .unwrap_or_default();
                    let target_dir = active_hud
                        .lock()
                        .ok()
                        .and_then(|hud| hud.current_snapshot())
                        .and_then(|snapshot| snapshot_folder(&snapshot, &fallback_dir))
                        .or_else(|| (!fallback_dir.trim().is_empty()).then_some(fallback_dir));
                    if let Some(item) = window.upgrade() {
                        match target_dir {
                            Some(dir) => match file_dialogs::open(&dir) {
                                Ok(()) => {
                                    item.set_action_error(false);
                                    item.set_action_text("已打开保存目录".into());
                                }
                                Err(error) => {
                                    item.set_action_error(true);
                                    item.set_action_text(format!("无法打开目录：{error}").into());
                                }
                            },
                            None => {
                                item.set_action_error(true);
                                item.set_action_text("当前任务未设置保存目录".into());
                            }
                        }
                    }
                }
                "pause" | "resume" | "retry" | "cancel" => {
                    let task_id = active_hud.lock().ok().and_then(|hud| hud.primary_task_id());
                    if let Some(task_id) = task_id {
                        let action_gen =
                            hud_action_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                        if action == "pause" {
                            if let Ok(mut hud) = active_hud.lock() {
                                hud.mark_pause_requested(&task_id);
                            }
                        }
                        if let Some(item) = window.upgrade() {
                            item.set_action_busy(true);
                            item.set_action_error(false);
                            item.set_pending_action(action.as_str().into());
                            item.set_action_text(
                                match action.as_str() {
                                    "pause" => "正在暂停…",
                                    "resume" => "正在继续…",
                                    "retry" => "正在重试…",
                                    _ => "正在取消…",
                                }
                                .into(),
                            );
                        }
                        let result_window = window.clone();
                        let result_task_id = task_id.clone();
                        let result_hud_task = Arc::clone(&rendered_hud_task);
                        let result_active_hud = Arc::clone(&active_hud);
                        let result_action_gen = Arc::clone(&hud_action_gen);
                        let sent_action = action.clone();
                        thread::spawn(move || {
                            let result = CoreIpcClient::connect().and_then(|mut client| {
                                client
                                    .command(CoreCommand::TaskAction { task_id, action })
                                    .and_then(core_feedback::command_result)
                            });
                            let _ = result_window.upgrade_in_event_loop(move |item| {
                                apply_hud_task_action_result(
                                    &item,
                                    &result_active_hud,
                                    &result_hud_task,
                                    &result_action_gen,
                                    action_gen,
                                    &result_task_id,
                                    &sent_action,
                                    result,
                                );
                            });
                        });
                    } else if let Some(item) = window.upgrade() {
                        item.set_action_error(true);
                        item.set_action_text("当前没有可操作的下载任务".into());
                    }
                }
                _ => {}
            }
        }
    });
    bind_confirm_commands(&confirm, &offer_state, &workbench);
    bind_complete_commands(
        &complete,
        &confirm,
        &completed_task,
        &complete_shown_at,
        &workbench,
        &runtime_settings,
        &complete_results_tx,
    );

    let (tx, rx) = mpsc::sync_channel::<Vec<EventEnvelope>>(8);
    thread::spawn({
        let confirm = confirm.as_weak();
        let event_state = offer_state.clone();
        move || event_loop(tx, initial_sequence, confirm, event_state)
    });
    let clipboard_filter = Rc::new(RefCell::new(ClipboardOfferFilter::default()));
    // IPC 线程只在收到事件后唤醒界面；空闲时不再每秒轮询 250 次。
    confirm.on_core_events_ready({
        let workbench = Rc::clone(&workbench);
        let native_workbench = Rc::clone(&native_workbench);
        let ui_sequence = Rc::clone(&ui_sequence);
        let active_hud = Arc::clone(&active_hud);
        let rendered_hud_task = Arc::clone(&rendered_hud_task);
        let hud_action_gen = Arc::clone(&hud_action_gen);
        let completed_task = Rc::clone(&completed_task);
        let completed_notified = Rc::clone(&completed_notified);
        let complete_shown_at = Rc::clone(&complete_shown_at);
        let clipboard_filter = Rc::clone(&clipboard_filter);
        let settings_reload = settings_reload.clone();
        let runtime_settings = Rc::clone(&runtime_settings);
        let presenter_settings = Arc::clone(&presenter_settings);
        let progress_user_moved = Arc::clone(&progress_user_moved);
        let confirm = confirm.as_weak();
        let progress = progress.as_weak();
        let complete = complete.as_weak();
        move || {
            while let Ok(complete_result) = complete_results_rx.try_recv() {
                if let Some(complete_win) = complete.upgrade() {
                    let wb = workbench.borrow().clone();
                    apply_complete_command_result(
                        &complete_win,
                        wb.as_deref(),
                        &complete_shown_at,
                        runtime_settings.borrow().show_complete,
                        complete_result,
                    );
                }
            }
            while let Ok(response) = settings_responses.try_recv() {
                let next =
                    handle_settings_response(&response, &presenter_settings, &runtime_settings);
                if let Some(next) = next {
                    if let (Some(confirm), Some(progress), Some(complete)) =
                        (confirm.upgrade(), progress.upgrade(), complete.upgrade())
                    {
                        apply_runtime_settings(&confirm, &progress, &complete, next);
                        if confirm.window().is_visible() {
                            if let Ok(settings) = presenter_settings.lock() {
                                let current_dir = confirm.get_download_dir().to_string();
                                sync_confirm_selectors(&confirm, &settings, &current_dir, None);
                            }
                        }
                        if !next.show_progress {
                            let _ = progress.hide();
                        }
                        if !next.show_complete && !has_active_power_countdown(&complete) {
                            complete_shown_at.set(None);
                            let _ = complete.hide();
                        }
                    }
                }
            }
            // 先全部取出再分发，避免嵌套模态消息循环重入时借用冲突。
            let mut batches = Vec::new();
            while let Ok(events) = rx.try_recv() {
                batches.push(events);
            }
            for events in batches {
                for envelope in events {
                    ui_sequence.set(ui_sequence.get().max(envelope.sequence));
                    if matches!(envelope.event, CoreEvent::Shutdown) {
                        trace("received CoreEvent::Shutdown; exiting presenter event loop");
                        let _ = slint::quit_event_loop();
                        return;
                    }
                    if should_auto_open_workbench(
                        native_workbench.get(),
                        workbench.borrow().is_none(),
                        &envelope.event,
                    ) {
                        if let Some(confirm) = confirm.upgrade() {
                            confirm.invoke_open_workbench(true, "".into());
                        }
                    }
                    let current_workbench = workbench.borrow().clone();
                    if let Some(window) = current_workbench.as_ref() {
                        window.apply(&envelope);
                    }
                    match envelope.event {
                        CoreEvent::HandoffOffered { .. } | CoreEvent::HandoffResolved { .. } => {}
                        CoreEvent::SettingsChanged { .. } => {
                            let _ = settings_reload.send(());
                        }
                        CoreEvent::PowerActionCleared { .. } => {
                            if let Some(item) = complete.upgrade() {
                                clear_complete_power_state(
                                    &item,
                                    &complete_shown_at,
                                    runtime_settings.borrow().show_complete,
                                );
                            }
                        }
                        CoreEvent::ClipboardOffer { urls } => {
                            if let Some(urls) = clipboard_filter
                                .borrow_mut()
                                .accept(&urls, std::time::Instant::now())
                            {
                                if native_workbench.get() && workbench.borrow().is_none() {
                                    if let Some(confirm) = confirm.upgrade() {
                                        confirm.invoke_open_workbench(true, "".into());
                                    }
                                }
                                let current_workbench = workbench.borrow().clone();
                                if let Some(window) = current_workbench.as_ref() {
                                    window.open_clipboard_offer(&urls);
                                }
                            }
                        }
                        CoreEvent::TaskCreated { snapshot }
                        | CoreEvent::TaskUpdated { snapshot }
                        | CoreEvent::TaskProgress { snapshot } => {
                            let fallback_dir = presenter_settings
                                .lock()
                                .map(|settings| settings.download_dir.clone())
                                .unwrap_or_default();
                            let workbench_visible = current_workbench
                                .as_ref()
                                .is_some_and(|window| window.window.window().is_visible());
                            update_task_windows(
                                snapshot,
                                PresenterRuntimeSettings {
                                    workbench_visible,
                                    ..*runtime_settings.borrow()
                                },
                                &fallback_dir,
                                &progress,
                                &complete,
                                &active_hud,
                                &rendered_hud_task,
                                &hud_action_gen,
                                &completed_task,
                                &completed_notified,
                                Some(&complete_shown_at),
                                Some(&progress_user_moved),
                            );
                        }
                        CoreEvent::TaskDeleted { task_id } => {
                            completed_notified.borrow_mut().remove(&task_id);
                            if completed_task.borrow().as_deref() == Some(task_id.as_str()) {
                                *completed_task.borrow_mut() = None;
                                if let Some(item) = complete.upgrade() {
                                    item.set_task_id("".into());
                                    if !has_active_power_countdown(&item) {
                                        complete_shown_at.set(None);
                                        let _ = item.hide();
                                    }
                                } else {
                                    complete_shown_at.set(None);
                                }
                            }
                            let (primary, position, processing_elapsed) = active_hud
                                .lock()
                                .map(|mut hud| {
                                    let primary = hud.remove(&task_id);
                                    let pos = hud.task_position();
                                    let elapsed = primary.as_ref().and_then(|task| {
                                        hud.processing_elapsed_secs(
                                            &task.task_id,
                                            std::time::Instant::now(),
                                        )
                                    });
                                    (primary, pos, elapsed)
                                })
                                .unwrap_or((None, (0, 0), None));
                            let fallback_dir = presenter_settings
                                .lock()
                                .map(|settings| settings.download_dir.clone())
                                .unwrap_or_default();
                            match primary {
                                Some(primary) => {
                                    reset_progress_action_for_new_task(
                                        &progress,
                                        &rendered_hud_task,
                                        &hud_action_gen,
                                        &primary.task_id,
                                    );
                                    render_progress_hud(
                                        &progress,
                                        PresenterRuntimeSettings {
                                            workbench_visible: current_workbench
                                                .as_ref()
                                                .is_some_and(|w| w.window.window().is_visible()),
                                            ..*runtime_settings.borrow()
                                        },
                                        &primary,
                                        position,
                                        &fallback_dir,
                                        processing_elapsed,
                                        Some(&progress_user_moved),
                                    )
                                }
                                None => {
                                    clear_progress_hud_task_state(
                                        &rendered_hud_task,
                                        &hud_action_gen,
                                    );
                                    if let Some(item) = progress.upgrade() {
                                        item.set_action_busy(false);
                                        item.set_action_error(false);
                                        item.set_action_text("".into());
                                        let _ = item.hide();
                                    }
                                }
                            }
                        }
                        CoreEvent::PowerActionPending {
                            action,
                            title,
                            delay_seconds,
                        } => {
                            if let Some(item) = complete.upgrade() {
                                let (head, tail) = split_name_tail(&title);
                                item.set_filename(head.into());
                                item.set_filename_tail(tail.into());
                                if item.get_details().is_empty() {
                                    item.set_details("全部下载任务已完成".into());
                                }
                                item.set_power_hint(
                                    format!(
                                        "{} 将在 {} 秒后执行",
                                        power_label(&action),
                                        delay_seconds
                                    )
                                    .into(),
                                );
                                item.set_power_action_label(power_label(&action).into());
                                item.set_power_seconds(
                                    i32::try_from(delay_seconds).unwrap_or(i32::MAX),
                                );
                                complete_shown_at.set(Some(std::time::Instant::now()));
                                present_complete_toast(&item);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    // Keep popup windows strictly hidden at startup so MainWindowTitle on
    // `--workbench` launch is always the Workbench window and zero ghost
    // topmost windows exist. Signal readiness on the first event-loop tick.
    let ready_timer = Timer::default();
    ready_timer.start(TimerMode::SingleShot, Duration::from_millis(1), || {
        write_ready_marker();
    });

    show_next_offer(&confirm.as_weak(), &offer_state);
    if args.iter().any(|arg| arg == "--workbench") {
        confirm.invoke_open_workbench(
            true,
            hls_client::workbench_launch_id().unwrap_or_default().into(),
        );
    } else if !initial_recent_quick_tasks.is_empty() {
        let initial_snapshot = known_tasks
            .lock()
            .map(|tasks| tasks.tasks().to_vec())
            .unwrap_or_default();
        let fallback_dir = presenter_settings
            .lock()
            .map(|settings| settings.download_dir.clone())
            .unwrap_or_default();
        for completed_quick in recent_quick_completed_tasks_for_cold_hud(
            &initial_snapshot,
            &initial_recent_quick_tasks,
        ) {
            update_task_windows(
                completed_quick,
                *runtime_settings.borrow(),
                &fallback_dir,
                &progress.as_weak(),
                &complete.as_weak(),
                &active_hud,
                &rendered_hud_task,
                &hud_action_gen,
                &completed_task,
                &completed_notified,
                Some(&complete_shown_at),
                Some(&progress_user_moved),
            );
        }
    }
    slint::run_event_loop_until_quit()?;
    processing_timer.stop();
    ready_timer.stop();
    Ok(())
}

/// 完成窗口复用同一个实例：每次显示后下一帧再把 entered 置真，完成标记才会真正播放一次进场。
fn play_complete_entrance(item: &CompleteWindow) {
    let weak = item.as_weak();
    slint::Timer::single_shot(Duration::from_millis(16), move || {
        if let Some(item) = weak.upgrade() {
            item.set_entered(true);
        }
    });
}

fn write_ready_marker() {
    let Some(path) = env::var_os("HLS_V7_PRESENTER_READY_FILE") else {
        return;
    };
    let _ = std::fs::write(path, b"ready\n");
}

fn connect_or_start_core() -> Result<CoreIpcClient, String> {
    if let Ok(client) = CoreIpcClient::connect_existing(Duration::from_millis(25)) {
        return Ok(client);
    }
    #[cfg(windows)]
    let _launch_guard = hls_client::instance::lock_core_launch()?;
    if let Ok(client) = CoreIpcClient::connect_existing(Duration::from_millis(25)) {
        return Ok(client);
    }
    let root = install_root().ok_or_else(|| "找不到应用安装目录".to_string())?;
    hls_client::clear_user_shutdown();
    spawn_core(&root)?;
    // One connection deadline includes all pipe retries. Repeating connect()
    // would multiply its two-second timeout and hide startup errors for minutes.
    CoreIpcClient::connect_existing(Duration::from_secs(10))
        .map_err(|error| format!("下载引擎启动失败：{error}"))
}

/// Persist a remembered category directory without clobbering concurrent
/// workbench edits: fetch fresh settings from the Core, merge only the single
/// category being remembered into the fresh map, then write the whole setting
/// back. The presenter-local cache always records the user's choice so the
/// rest of this session offers the same directory.
fn remember_category_directory(
    client: &mut CoreIpcClient,
    presenter_settings: &Arc<Mutex<PresenterSettings>>,
    category: &str,
    directory: String,
) -> Result<(), String> {
    if let Ok(mut settings) = presenter_settings.lock() {
        settings.remember(category, directory.clone());
    }
    let response = client.load_settings()?;
    // Never write back a derived default: a non-Settings response must not
    // blank the other three categories in the stored map.
    let CorePipeResponse::Settings { .. } = &response else {
        return Err(core_feedback::response_error(&response)
            .unwrap_or("下载引擎返回了无效的设置响应")
            .to_owned());
    };
    let mut fresh = PresenterSettings::from_response(Some(&response));
    fresh.remember(category, directory);
    client
        .command(CoreCommand::SetSetting {
            key: "browser_category_dirs".into(),
            value: serde_json::Value::String(fresh.category_dirs_json()),
        })
        .and_then(core_feedback::command_result)
}

fn should_quit_for_user_shutdown(user_shutdown_active: bool, core_revive_in_flight: bool) -> bool {
    user_shutdown_active && !core_revive_in_flight
}

fn maybe_revive_offline_core(
    explicit_native: bool,
    core_online: &std::sync::atomic::AtomicBool,
    core_revive_in_flight: &Arc<std::sync::atomic::AtomicBool>,
    is_user_shutdown: impl FnOnce() -> bool,
    revive: impl FnOnce() -> Result<(), String> + Send + 'static,
    on_result: impl FnOnce(Result<(), String>) + Send + 'static,
) -> bool {
    if !explicit_native
        || core_online.load(std::sync::atomic::Ordering::Acquire)
        || is_user_shutdown()
    {
        return false;
    }
    if core_revive_in_flight
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }
    let in_flight = Arc::clone(core_revive_in_flight);
    thread::spawn(move || {
        struct ReviveGuard(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for ReviveGuard {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _guard = ReviveGuard(in_flight);
        let result = revive();
        on_result(result);
    });
    true
}

fn trace(message: &str) {
    if let Some(path) = env::var_os("HLS_V7_PRESENTER_TRACE_FILE") {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "[presenter {}] {message}", std::process::id());
        }
    } else if env::var_os("HLS_V7_PRESENTER_TRACE").is_some() {
        let _ = writeln!(std::io::stderr(), "[presenter] {message}");
    }
}

/// Subclass procedure suppressing standard non-client chrome on frameless Slint popups.
///
/// # Safety
/// Must only be invoked by `comctl32` subclass dispatch for an `HWND` subclassed via
/// `SetWindowSubclass` (or directly in unit tests with a valid or zero `WM_STYLECHANGING`
/// `STYLESTRUCT` pointer when `message == WM_STYLECHANGING` and `wparam as i32 == GWL_STYLE`).
#[cfg(windows)]
unsafe extern "system" fn frameless_window_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    subclass_id: usize,
    _data: usize,
) -> isize {
    use windows_sys::Win32::UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass},
        WindowsAndMessaging::{
            GWL_STYLE, STYLESTRUCT, WM_NCACTIVATE, WM_NCDESTROY, WM_NCPAINT, WM_STYLECHANGING,
            WS_CAPTION,
        },
    };
    match message {
        // 保留 Winit 的焦点状态更新，但禁止 DefWindowProc 在失焦时绘制系统标题和白边。
        WM_NCACTIVATE => DefSubclassProc(hwnd, message, wparam, -1),
        WM_NCPAINT => 0,
        // Winit 在更新置顶/可见状态时会重新加上 WS_CAPTION；这些自绘浮窗不使用系统标题栏。
        WM_STYLECHANGING if wparam as i32 == GWL_STYLE => {
            let style = lparam as *mut STYLESTRUCT;
            if !style.is_null() {
                (*style).styleNew &= !WS_CAPTION;
            }
            0
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(frameless_window_proc), subclass_id);
            DefSubclassProc(hwnd, message, wparam, lparam)
        }
        _ => DefSubclassProc(hwnd, message, wparam, lparam),
    }
}

/// 与 `Tokens.card-radius` 保持一致的无边框窗口圆角（逻辑像素）。
#[cfg_attr(not(windows), allow(dead_code))]
const CARD_RADIUS: f32 = 8.0;

#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    // SAFETY: `AttachConsole(ATTACH_PARENT_PROCESS)` attaches stdio handles to the parent console
    // when invoked from a terminal (`--self-test`) and fails harmlessly with 0 when none exists.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

#[cfg(test)]
#[path = "hot_main/tests.rs"]
mod tests;
