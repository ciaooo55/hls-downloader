#[test]
fn blocked_system_download_does_not_delay_interactive_commands() {
    use super::{Workbench, WorkbenchJob};
    use hls_client::{CoreCommand, CorePipeRequest};
    use std::{sync::mpsc, time::Duration};

    let (started, entered) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (finished, completed) = mpsc::channel();
    let system = Workbench::spawn_job_worker(8, move |job| {
        assert!(matches!(job, WorkbenchJob::Request(request)
            if matches!(*request, CorePipeRequest::Command { command: CoreCommand::DownloadUpdate, .. })));
        started.send(()).unwrap();
        blocked.recv().unwrap();
        finished.send("system").unwrap();
        false
    });
    let (dispatched, interactive) = mpsc::channel();
    let commands = Workbench::spawn_job_worker(32, move |job| {
        assert!(matches!(job, WorkbenchJob::Request(request)
            if matches!(*request, CorePipeRequest::Command { command: CoreCommand::TaskAction { ref action, .. }, .. } if action == "pause")));
        dispatched.send(()).unwrap();
        false
    });
    system
        .send(WorkbenchJob::Request(Box::new(CorePipeRequest::Command {
            request_id: 1,
            command: CoreCommand::DownloadUpdate,
        })))
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    commands
        .send(WorkbenchJob::Request(Box::new(CorePipeRequest::Command {
            request_id: 2,
            command: CoreCommand::TaskAction {
                task_id: "task".into(),
                action: "pause".into(),
            },
        })))
        .unwrap();
    let result = interactive.recv_timeout(Duration::from_secs(5));
    assert!(completed.try_recv().is_err());
    release.send(()).unwrap();
    result.unwrap();
    assert_eq!(
        completed.recv_timeout(Duration::from_secs(5)).unwrap(),
        "system"
    );
}

use super::editor::editor_spec;
use super::*;

#[test]
fn copy_uses_visible_task_ids_in_order_even_before_output_paths_refresh() {
    let mut state = TaskList::default();
    for id in ["first", "paused", "hidden", "last"] {
        state.tasks.insert(
            id.into(),
            TaskSnapshot {
                task_id: id.into(),
                available_actions: if id == "paused" {
                    vec!["resume".into()]
                } else {
                    vec!["open".into()]
                },
                ..Default::default()
            },
        );
        state.selected.insert(id.into());
    }
    state.visible = vec!["last".into(), "paused".into(), "first".into()];
    assert_eq!(task_action_ids(&state, "copy_file"), ["last", "first"]);
}

#[test]
fn queue_moves_keep_selected_blocks_in_queue_order_at_both_edges() {
    let mut state = TaskList::default();
    state.sort = "queue:desc".into();
    state.replace(
        (1..=5)
            .map(|index| TaskSnapshot {
                task_id: index.to_string(),
                queue_index: index,
                status: "queued".into(),
                available_actions: ["queue_up", "queue_down", "queue_top", "queue_bottom"]
                    .map(String::from)
                    .into(),
                ..Default::default()
            })
            .collect(),
        1,
    );
    state.selected = ["1", "2", "4", "5"].map(String::from).into();
    assert_eq!(task_action_ids(&state, "queue_up"), ["4", "5"]);
    assert_eq!(task_action_ids(&state, "queue_down"), ["2", "1"]);
    assert_eq!(task_action_ids(&state, "queue_top"), ["5", "4", "2", "1"]);
    assert_eq!(
        task_action_ids(&state, "queue_bottom"),
        ["1", "2", "4", "5"]
    );
}

#[test]
fn multi_select_plays_only_the_anchor_and_refresh_waits_for_engine() {
    crate::offscreen::OffscreenPlatform::init_test();
    let tasks = ["a", "b"].map(|id| TaskSnapshot {
        task_id: id.into(),
        status: "paused".into(),
        filename: "clip.mp4".into(),
        resource_kind: ResourceKind::File,
        url: "https://example.test/clip.mp4".into(),
        playback_ready: true,
        ..Default::default()
    });
    let ui = Workbench::new(tasks.into(), 1, true, false, true).unwrap();
    let (tx, rx) = mpsc::sync_channel(4);
    *ui.commands.borrow_mut() = tx;
    ui.state.borrow_mut().select("a", false, false);
    ui.state.borrow_mut().select("b", true, false);
    ui.action("task:play");
    let WorkbenchJob::Request(request) = rx.try_recv().unwrap() else {
        panic!("expected one play request")
    };
    assert!(
        matches!(*request, CorePipeRequest::Command { command: CoreCommand::PlayTask { ref task_id }, .. } if task_id == "b")
    );
    ui.action("task:refresh_browser");
    let WorkbenchJob::Request(request) = rx.try_recv().unwrap() else {
        panic!("expected refresh")
    };
    assert!(ui.details.borrow().is_none());
    ui.response(CorePipeResponse::Error {
        request_id: request.request_id(),
        code: "core_command_failed".into(),
        message: "任务已移除".into(),
    });
    assert!(ui.details.borrow().is_none());
    assert_eq!(ui.window.get_notice().as_str(), "任务已移除");
    ui.action("task:refresh_browser");
    let WorkbenchJob::Request(request) = rx.try_recv().unwrap() else {
        panic!("expected refresh")
    };
    ui.response(CorePipeResponse::Events {
        request_id: request.request_id().unwrap(),
        events: vec![],
    });
    assert_eq!(ui.details.borrow().as_ref().unwrap().0, "b");
}

#[test]
fn completed_rows_open_or_play_and_batch_start_never_redownloads() {
    let mut task = TaskSnapshot {
        status: "completed".into(),
        available_actions: vec!["open".into(), "open_folder".into(), "retry".into()],
        ..Default::default()
    };
    assert_eq!(row(&task, false).primary_action.as_str(), "open");
    assert_eq!(task_start_action(&task), None);
    assert!(task_action_allowed(&task, "retry"));
    task.filename = "视频.mp4".into();
    task.playback_ready = true;
    assert_eq!(row(&task, false).primary_action.as_str(), "play");
    task.status = "completed".into();
    task.output_missing = true;
    task.available_actions = vec!["retry".into(), "delete".into()];
    assert_eq!(row(&task, false).primary_action.as_str(), "retry");
    assert!(!task_action_allowed(&task, "cast"));
    assert!(!task_action_allowed(&task, "push_tvbox"));
    assert_eq!(task_start_action(&task), None);
    task.playback_ready = false;
    task.status = "failed".into();
    assert_eq!(row(&task, false).primary_action.as_str(), "retry");
    assert_eq!(task_start_action(&task), Some("retry"));
    task.status = "paused".into();
    task.available_actions = vec!["resume".into(), "retry".into(), "delete".into()];
    assert_eq!(task_start_action(&task), Some("resume"));
    task.status = "queued".into();
    task.available_actions = vec!["start".into(), "delete".into()];
    assert_eq!(task_start_action(&task), Some("start"));
    task.status = "downloading".into();
    task.available_actions = vec!["pause".into(), "cancel".into()];
    assert_eq!(task_start_action(&task), None);
}

#[test]
fn ready_non_media_files_keep_open_as_the_primary_action() {
    for filename in [
        "资料.bin",
        "资料.zip",
        "照片.jpg",
        "照片.png",
        "封面.webp",
        "清单.mpd",
        "无扩展名",
    ] {
        let task = TaskSnapshot {
            filename: filename.into(),
            status: "completed".into(),
            playback_ready: true,
            available_actions: vec!["open".into(), "open_folder".into(), "retry".into()],
            ..Default::default()
        };
        assert_eq!(
            row(&task, false).primary_action.as_str(),
            "open",
            "{filename}"
        );
        for action in ["play", "cast"] {
            assert!(!task_action_allowed(&task, action), "{filename}: {action}");
        }
    }
}

#[test]
fn playback_requires_ready_media_or_an_explicit_core_action() {
    for (filename, resource_kind) in [
        ("视频.MP4", ResourceKind::File),
        ("音频.mp3", ResourceKind::File),
        ("无扩展名", ResourceKind::Hls),
        ("无扩展名", ResourceKind::Dash),
        ("无扩展名", ResourceKind::Live),
    ] {
        let mut task = TaskSnapshot {
            filename: filename.into(),
            resource_kind,
            ..Default::default()
        };
        for action in ["play", "cast"] {
            assert!(!task_action_allowed(&task, action));
        }
        task.playback_ready = true;
        for action in ["play", "cast"] {
            assert!(task_action_allowed(&task, action));
        }
    }
    let mut task = TaskSnapshot {
        available_actions: vec!["play".into()],
        ..Default::default()
    };
    assert!(task_action_allowed(&task, "play"));
    assert!(!task_action_allowed(&task, "cast"));
    task.available_actions = vec!["cast".into()];
    assert!(!task_action_allowed(&task, "play"));
    assert!(task_action_allowed(&task, "cast"));
}

#[test]
fn cast_source_uses_the_focused_ready_task_and_respects_selection_and_filter() {
    let mut state = TaskList::default();
    state.replace(
        vec![
            TaskSnapshot {
                task_id: "first".into(),
                filename: "first.mp4".into(),
                playback_ready: true,
                ..Default::default()
            },
            TaskSnapshot {
                task_id: "focused".into(),
                filename: "focused.mp4".into(),
                playback_ready: true,
                ..Default::default()
            },
            TaskSnapshot {
                task_id: "archive".into(),
                filename: "archive.zip".into(),
                ..Default::default()
            },
        ],
        1,
    );
    state.select("first", false, false);
    state.select("focused", true, false);
    assert_eq!(
        selected_task_for(&state, "cast").map(|task| task.task_id.as_str()),
        Some("focused")
    );
    state.query = "first".into();
    state.rebuild();
    assert_eq!(
        selected_task_for(&state, "cast").map(|task| task.task_id.as_str()),
        Some("first"),
        "a filtered-out focused task cannot become the cast source"
    );
    state.query.clear();
    state.rebuild();
    state.select("archive", false, false);
    assert!(selected_task_for(&state, "cast").is_none());
    state.select("first", false, false);
    state.tasks.get_mut("first").unwrap().playback_ready = false;
    assert!(selected_task_for(&state, "cast").is_none());
}

#[test]
fn editor_spec_marks_header_validation_failures_as_advanced() {
    crate::offscreen::OffscreenPlatform::init_test();
    let editor = TaskEditorWindow::new().unwrap();
    let missing_url = editor_spec(&editor, &[], None).unwrap_err();
    assert!(!missing_url.advanced);

    editor.set_url("https://cdn.example.test/video.mp4".into());
    editor.set_headers("MalformedHeaderWithoutColon".into());
    let bad_header = editor_spec(&editor, &[], None).unwrap_err();
    assert!(bad_header.advanced);
}

#[test]
fn inspector_skips_rebuilds_while_closed_and_shows_single_line_connections_when_opened() {
    crate::offscreen::OffscreenPlatform::init_test();
    let task = TaskSnapshot {
        task_id: "insp-1".into(),
        filename: "movie.mp4".into(),
        status: "downloading".into(),
        active_workers: 4,
        completed_ranges: 1,
        total_ranges: 4,
        total_bytes: Some(4 * 1024 * 1024),
        connection_hint: "动态分段传输中".into(),
        connection_parts: vec![
            hls_client::ConnectionPart {
                start: 0,
                end: 1024 * 1024 - 1,
                done: 1024 * 1024,
                state: "done".into(),
            },
            hls_client::ConnectionPart {
                start: 1024 * 1024,
                end: 2 * 1024 * 1024 - 1,
                done: 512 * 1024,
                state: "active".into(),
            },
        ],
        speed_history: vec![100_000, 200_000, 300_000],
        ..Default::default()
    };
    let workbench = Workbench::new(vec![task], 1, false, true, true).unwrap();
    workbench.state.borrow_mut().select("insp-1", false, false);
    workbench.render_selection();
    // While closed, heavy inspector VecModels must not be rebuilt.
    assert!(!workbench.window.get_inspector_open());
    assert_eq!(workbench.window.get_inspector_segments().row_count(), 0);
    assert_eq!(
        workbench.window.get_inspector_speed_history().row_count(),
        0
    );

    // Opening the inspector via Alt+I immediately renders fresh data with a single-line summary.
    workbench.window.show().unwrap();
    workbench
        .window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Alt.into(),
        });
    workbench
        .window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "i".into() });
    workbench
        .window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: "i".into() });
    workbench
        .window
        .window()
        .dispatch_event(slint::platform::WindowEvent::KeyReleased {
            text: slint::platform::Key::Alt.into(),
        });
    assert!(workbench.window.get_inspector_open());
    assert_eq!(workbench.window.get_inspector_title().as_str(), "movie.mp4");
    assert_eq!(workbench.window.get_inspector_segments().row_count(), 2);
    assert_eq!(
        workbench.window.get_inspector_speed_history().row_count(),
        3
    );
    let connections = workbench.window.get_inspector_connections();
    assert!(!connections.contains('\n'));
    assert!(connections.contains("4 个活动连接"));
    workbench.window.hide().unwrap();
}

#[test]
fn editor_queue_loading_retries_after_failure_and_reconnect() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (tx, rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = tx;
    for _ in 0..2 {
        workbench.open_editor("new");
        let id = match rx.recv().unwrap() {
            WorkbenchJob::Request(request) => match *request {
                CorePipeRequest::LoadSettings { request_id } => request_id,
                _ => panic!("opening an editor must retry missing settings"),
            },
            _ => panic!("expected a settings request"),
        };
        let editor = workbench.editor.borrow().as_ref().unwrap().clone_strong();
        assert!(!editor.get_queues_loaded());
        workbench.response(CorePipeResponse::Error {
            request_id: Some(id),
            code: "ui_connection".into(),
            message: "retry later".into(),
        });
    }
    workbench.replace(Vec::new(), 2);
    let mut id = None;
    for job in std::iter::from_fn(|| rx.try_recv().ok()) {
        match job {
            WorkbenchJob::Request(request) => match *request {
                CorePipeRequest::LoadSettings { request_id } => {
                    assert!(id.replace(request_id).is_none(), "single settings retry");
                }
                CorePipeRequest::Capabilities { .. } => {}
                CorePipeRequest::Command {
                    command: CoreCommand::PlayerControl { ref action },
                    ..
                } if action == "status" => {}
                other => panic!("unexpected reconnect request: {other:?}"),
            },
            _ => panic!("unexpected reconnect job"),
        }
    }
    let id = id.expect("reconnect must retry missing settings");
    let settings = serde_json::from_value(serde_json::json!({
        "type": "settings", "request_id": id,
        "takeover_enabled": true, "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0, "download_dir": "D:/Media",
        "queue_profiles": [{"id": "default", "name": "默认队列", "priority": 0}]
    }))
    .unwrap();
    workbench.response(settings);
    let editor = workbench.editor.borrow().as_ref().unwrap().clone_strong();
    assert!(editor.get_queues_loaded());
    assert_eq!(
        editor.get_queue_names().row_data(0).unwrap().as_str(),
        "默认队列"
    );
    workbench.open_editor("new");
    assert!(
        rx.try_recv().is_err(),
        "loaded queue settings must be reused"
    );
    if let Some(editor) = workbench.editor.borrow().as_ref() {
        let _ = editor.hide();
    }
    workbench.window.hide().unwrap();
}

#[test]
fn removing_filtered_queue_keeps_search_and_refreshes_visible_tasks() {
    crate::offscreen::OffscreenPlatform::init_test();
    let tasks = ["lesson.mp4", "other.mp4"].map(|name| TaskSnapshot {
        task_id: name.into(),
        filename: name.into(),
        status: "completed".into(),
        ..Default::default()
    });
    let workbench = Workbench::new(tasks.into(), 1, false, true, true).unwrap();
    let settings = |request_id, profiles: serde_json::Value| {
        serde_json::from_value(serde_json::json!({
            "type": "settings", "request_id": request_id,
            "takeover_enabled": true, "takeover_minimum_bytes": 0,
            "speed_limit_kib": 0, "download_dir": "D:/Downloads",
            "queue_profiles": profiles
        }))
        .unwrap()
    };
    workbench.window.invoke_query_edited("lesson".into());
    workbench.window.invoke_filter("queue:review".into());
    workbench.response(settings(
        1,
        serde_json::json!([
            {"id": "review", "name": "Review", "priority": 1}
        ]),
    ));
    assert_eq!(workbench.state.borrow().filter, "queue:review");
    assert_eq!(workbench.rows.row_count(), 0);

    workbench.response(settings(2, serde_json::json!([])));
    assert_eq!(workbench.rows.row_count(), 1);
    let state = workbench.state.borrow();
    assert_eq!(state.filter, "all");
    assert_eq!(state.query, "lesson");
    assert_eq!(
        state.visible_completed().cloned().collect::<Vec<_>>(),
        ["lesson.mp4"]
    );
}

#[test]
fn reconnect_refreshes_cached_settings_without_discarding_drafts() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (tx, rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = tx;
    let settings = |request_id, directory: &str, queue_name: &str| -> CorePipeResponse {
        serde_json::from_value(serde_json::json!({
            "type": "settings", "request_id": request_id,
            "takeover_enabled": true, "takeover_minimum_bytes": 0,
            "speed_limit_kib": 0, "download_dir": directory,
            "queue_profiles": [{"id": "default", "name": queue_name, "priority": 0}]
        }))
        .unwrap()
    };
    let original = settings(1, "D:/Original", "原队列");
    workbench.response(original.clone());
    workbench.open_settings(&original);
    workbench
        .settings
        .borrow_mut()
        .as_mut()
        .unwrap()
        .edit("download_dir", "D:/Unsaved")
        .unwrap();
    workbench.replace(Vec::new(), 2);
    let request_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|job| match job {
            WorkbenchJob::Request(request) => match *request {
                CorePipeRequest::LoadSettings { request_id } => Some(request_id),
                _ => None,
            },
            _ => None,
        })
        .expect("reconnect must refresh an existing settings cache");
    workbench.response(settings(request_id, "E:/Updated", "更新队列"));
    {
        let settings = workbench.settings.borrow();
        let settings = settings.as_ref().unwrap();
        assert_eq!(settings.values["download_dir"], "E:/Updated");
        assert_eq!(
            settings.storage_changes().unwrap()["download_dir"],
            "D:/Unsaved"
        );
    }
    workbench.open_editor_with_prefill("new", false);
    let editor = workbench.editor.borrow();
    let editor = editor.as_ref().unwrap();
    assert_eq!(editor.get_download_dir().as_str(), "E:/Updated");
    assert_eq!(
        editor.get_queue_names().row_data(0).unwrap().as_str(),
        "更新队列"
    );
    editor.hide().unwrap();
    workbench
        .settings
        .borrow()
        .as_ref()
        .unwrap()
        .window
        .hide()
        .unwrap();
    workbench.window.hide().unwrap();
}

#[test]
fn offer_keeps_custom_queue_until_settings_arrive() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (tx, _rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = tx;
    let offer = hls_client::ResourceOffer {
        url: "https://example.test/video.mp4".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer, "video.mp4", "D:/Media", "vip");
    let editor = workbench.editor.borrow().as_ref().unwrap().clone_strong();
    assert_eq!(
        editor.get_queue_id().as_str(),
        "vip",
        "loading queues must preserve the transferred selection"
    );
    let settings = serde_json::from_value(serde_json::json!({
        "type": "settings", "request_id": 99,
        "takeover_enabled": true, "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0, "download_dir": "D:/Media",
        "queue_profiles": [
            {"id": "default", "name": "默认队列", "priority": 0},
            {"id": "vip", "name": "视频队列", "priority": -10}
        ]
    }))
    .unwrap();
    workbench.response(settings);
    assert_eq!(editor.get_queue_id().as_str(), "vip");
    assert_eq!(editor.get_queue_index(), 0);
    assert!(editor.get_advanced_expanded());
    assert_eq!(editor_spec(&editor, &[], None).unwrap().queue_id, "vip");
}

#[test]
fn settings_actions_cannot_open_services_during_save() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (tx, rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = tx;
    let settings = serde_json::from_value(serde_json::json!({
        "type": "settings", "request_id": 1,
        "takeover_enabled": true, "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0, "download_dir": "D:/Media"
    }))
    .unwrap();
    workbench.open_settings(&settings);
    let window = workbench
        .settings
        .borrow()
        .as_ref()
        .unwrap()
        .window
        .clone_strong();
    window.set_busy(true);
    for action in ["default_cookie", "update", "extension"] {
        window.invoke_action(action.into());
    }
    assert!(workbench.service_settings.borrow().is_none());
    assert!(
        rx.try_recv().is_err(),
        "saving must not enqueue another service request"
    );
    workbench.settings_save_id.set(Some(77));
    window.hide().unwrap();
    workbench.open_settings(&settings);
    assert!(window.window().is_visible());
    assert!(window.get_busy());
    workbench.open_service_settings("credentials", "");
    assert!(workbench.service_settings.borrow().is_none());
    workbench.settings_save_id.set(None);
    window.set_busy(false);
    window.invoke_action("default_cookie".into());
    assert!(workbench.service_settings.borrow().is_some());
}

#[test]
fn sort_header_accepts_keyboard_activation() {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(
        vec![TaskSnapshot {
            task_id: "item".into(),
            filename: "file.bin".into(),
            status: "paused".into(),
            ..Default::default()
        }],
        1,
        false,
        true,
        true,
    )
    .unwrap();
    let (tx, _rx) = mpsc::sync_channel(8);
    *workbench.commands.borrow_mut() = tx;
    let window = &workbench.window;
    let actions = Rc::new(RefCell::new(Vec::new()));
    window.on_action({
        let actions = actions.clone();
        move |action| actions.borrow_mut().push(action.to_string())
    });
    window.show().unwrap();
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(1280., 700.),
    });
    slint::platform::update_timers_and_animations();
    let position = slint::LogicalPosition::new(
        window.get_sidebar_width() + window.get_content_inset() + 120.,
        window.get_command_height() + window.get_content_inset() + 18.,
    );
    for event in [
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    ] {
        window.window().dispatch_event(event);
    }
    assert_eq!(window.get_sort_column().as_str(), "name");
    assert!(!window.get_sort_descending());
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert!(window.get_sort_descending());
    assert!(
        actions.borrow().is_empty(),
        "header Enter must not open task details"
    );
    window.hide().unwrap();
}

#[test]
fn inspector_overlay_consumes_pointer_input() {
    use slint::platform::{PointerEventButton, WindowEvent};
    crate::offscreen::OffscreenPlatform::init_test();
    let tasks = (0..6)
        .map(|index| TaskSnapshot {
            task_id: format!("task-{index}"),
            filename: format!("file-{index}.bin"),
            status: "paused".into(),
            ..Default::default()
        })
        .collect();
    let workbench = Workbench::new(tasks, 1, false, true, true).unwrap();
    let window = &workbench.window;
    window.show().unwrap();
    window.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(800., 600.),
    });
    window.invoke_select_row("task-0".into(), false, false);
    window.set_inspector_open(true);
    slint::platform::update_timers_and_animations();
    let position = slint::LogicalPosition::new(600., 220.);
    for event in [
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    ] {
        window.window().dispatch_event(event);
    }
    assert!(workbench.state.borrow().selected.contains("task-0"));
    assert_eq!(window.get_selected_count(), 1);
    assert!(!window.get_box_selecting());
    window.hide().unwrap();
}

#[test]
fn menu_escape_preserves_selection_and_blocks_list_shortcuts() {
    use slint::platform::{Key, WindowEvent};
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(
        vec![TaskSnapshot {
            task_id: "selected".into(),
            filename: "file.bin".into(),
            status: "paused".into(),
            ..Default::default()
        }],
        1,
        false,
        true,
        true,
    )
    .unwrap();
    let window = &workbench.window;
    window.show().unwrap();
    window.invoke_select_row("selected".into(), false, false);
    let fired = Rc::new(RefCell::new(Vec::new()));
    window.on_action({
        let fired = fired.clone();
        move |action| fired.borrow_mut().push(action.to_string())
    });
    let keys = Rc::new(RefCell::new(Vec::new()));
    window.on_key_command({
        let keys = keys.clone();
        move |key, _, _| keys.borrow_mut().push(key.to_string())
    });
    for tools in [false, true] {
        window.set_context_open(!tools);
        window.set_tools_open(tools);
        for text in [Key::Delete.into(), Key::DownArrow.into(), " ".into()] {
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        assert!(fired.borrow().is_empty());
        assert!(keys.borrow().is_empty());
        window.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        });
        assert!(!window.get_context_open() && !window.get_tools_open());
        assert_eq!(
            window.get_selected_count(),
            1,
            "Escape dismisses the menu before clearing selection"
        );
        assert!(keys.borrow().is_empty());
    }
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    assert_eq!(
        keys.borrow().as_slice(),
        ["down"],
        "list shortcuts must resume once the menu is dismissed"
    );
    window.hide().unwrap();
}

#[test]
fn ui_show_new_download_and_clipboard_offer_open_prefilled_editor_with_queue_combo() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let settings: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 1,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0,
        "download_dir": "D:/Downloads",
        "queue_profiles": [
            {"id": "default", "name": "默认队列", "priority": 0},
            {"id": "vip", "name": "高速队列", "priority": -10}
        ]
    }))
    .unwrap();
    workbench.response(settings);

    workbench.apply(&EventEnvelope {
        sequence: 2,
        event: CoreEvent::UiShow {
            surface: "new_download".into(),
        },
    });
    {
        let editor = workbench.editor.borrow();
        let editor = editor
            .as_ref()
            .expect("new_download opens TaskEditorWindow");
        assert_eq!(editor.get_mode().as_str(), "new");
        assert_eq!(
            editor
                .get_queue_names()
                .iter()
                .map(String::from)
                .collect::<Vec<_>>(),
            vec!["高速队列", "默认队列"]
        );
        assert_eq!(editor.get_queue_id().as_str(), "default");
        assert_eq!(editor.get_queue_index(), 1);
        editor.invoke_queue_selected(0);
        assert_eq!(editor.get_queue_id().as_str(), "vip");
        editor.set_url("https://cdn.example.test/video.mp4".into());
        assert_eq!(editor_spec(editor, &[], None).unwrap().queue_id, "vip");
    }

    // Single URL clipboard offer -> "new" mode.
    workbench.open_clipboard_offer(&["https://example.test/a.zip".into()]);
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        assert_eq!(editor.get_mode().as_str(), "new");
        assert_eq!(editor.get_url().as_str(), "https://example.test/a.zip");
    }

    // Multi-URL clipboard offer -> "batch" mode.
    workbench.open_clipboard_offer(&[
        "https://example.test/1.bin".into(),
        "https://example.test/2.bin".into(),
    ]);
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        assert_eq!(editor.get_mode().as_str(), "batch");
        assert_eq!(
            editor.get_url().as_str(),
            "https://example.test/1.bin\nhttps://example.test/2.bin"
        );
    }

    // ConfirmWindow "更多设置" handoff -> prefilled single editor with offer fields & queue.
    let offer = hls_client::ResourceOffer {
        url: "https://cdn.example.test/stream/index.m3u8?sig=abc".into(),
        resource_kind: ResourceKind::Hls,
        request_method: "POST".into(),
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer, "lecture.mp4", "D:/Media", "vip");
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        assert_eq!(editor.get_mode().as_str(), "new");
        assert_eq!(editor.get_url().as_str(), offer.url);
        assert_eq!(editor.get_filename().as_str(), "lecture.mp4");
        assert_eq!(editor.get_download_dir().as_str(), "D:/Media");
        assert_eq!(editor.get_kind().as_str(), "HLS");
        assert_eq!(editor.get_method().as_str(), "POST");
        assert_eq!(editor.get_queue_id().as_str(), "vip");
        assert_eq!(editor.get_queue_index(), 0);
        assert!(editor.get_advanced_expanded());
        let _ = editor.hide();
    }
    workbench.window.hide().unwrap();
}

#[test]
fn delete_action_routes_to_themed_decision_window() {
    crate::offscreen::OffscreenPlatform::init_test();
    let task = TaskSnapshot {
        task_id: "del-1".into(),
        filename: "sample.bin".into(),
        status: "paused".into(),
        available_actions: vec!["delete".into()],
        ..Default::default()
    };
    let workbench = Workbench::new(vec![task], 1, false, true, true).unwrap();
    workbench.state.borrow_mut().select("del-1", false, false);
    workbench.render_selection();
    workbench.action("delete");
    assert!(workbench.system.borrow().as_ref().unwrap().keeps_ui_alive());
    workbench.window.hide().unwrap();
}

#[test]
fn speed_limit_pill_formats_and_toggles_cleanly() {
    assert_eq!(format_speed_limit_pill(false, 512), "全局限速：关");
    assert_eq!(format_speed_limit_pill(true, 0), "全局限速：关");
    assert_eq!(format_speed_limit_pill(true, 512), "全局限速：512 KB/s");
    assert_eq!(format_speed_limit_pill(true, 1024), "全局限速：1 MB/s");
    assert_eq!(format_speed_limit_pill(true, 1536), "全局限速：1.5 MB/s");

    // Turning on from 0 defaults to 1024 KiB/s.
    let (enabled, kib, values) = crate::presenter::toggle_hud_speed_limit(false, 0);
    assert!(enabled);
    assert_eq!(kib, 1024);
    assert_eq!(
        values["download_speed_limit_enabled"],
        serde_json::json!(true)
    );
    assert_eq!(values["download_speed_limit_kib"], serde_json::json!(1024));

    // Turning off preserves existing speed_limit_kib without overwriting it.
    let (enabled, kib, values) = crate::presenter::toggle_hud_speed_limit(true, 512);
    assert!(!enabled);
    assert_eq!(kib, 512);
    assert_eq!(
        values["download_speed_limit_enabled"],
        serde_json::json!(false)
    );
    assert!(!values.contains_key("download_speed_limit_kib"));

    // Turning back on with a saved non-zero limit keeps that limit.
    let (enabled, kib, values) = crate::presenter::toggle_hud_speed_limit(false, 512);
    assert!(enabled);
    assert_eq!(kib, 512);
    assert_eq!(
        values["download_speed_limit_enabled"],
        serde_json::json!(true)
    );
    assert!(!values.contains_key("download_speed_limit_kib"));
}

#[test]
fn pressed_menu_action_survives_selected_task_progress() {
    use slint::platform::{PointerEventButton, WindowEvent};

    crate::offscreen::OffscreenPlatform::init_test();
    let mut task = TaskSnapshot {
        task_id: "active".into(),
        filename: "clip.mp4".into(),
        status: "downloading".into(),
        available_actions: vec!["pause".into(), "cancel".into()],
        ..Default::default()
    };
    let workbench = Workbench::new(vec![task.clone()], 1, false, false, true).unwrap();
    let ui = &workbench.window;
    ui.show().unwrap();
    ui.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(1280., 900.),
    });
    ui.invoke_select_row("active".into(), false, false);
    let fired = Rc::new(RefCell::new(Vec::new()));
    ui.on_action({
        let fired = fired.clone();
        move |action| fired.borrow_mut().push(action.to_string())
    });
    ui.set_context_x(40.);
    ui.set_context_y(20.);
    ui.set_context_open(true);
    slint::platform::update_timers_and_animations();
    let position = slint::LogicalPosition::new(84., 75.);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    task.downloaded_bytes = 8192;
    workbench.apply(&EventEnvelope {
        sequence: 2,
        event: CoreEvent::TaskProgress { snapshot: task },
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(&*fired.borrow(), &["pause"]);
}

#[test]
fn escape_during_box_selection_cancels_drag_and_prevents_selection_resurrection() {
    use slint::platform::{Key, PointerEventButton, WindowEvent};

    crate::offscreen::OffscreenPlatform::init_test();
    let tasks: Vec<TaskSnapshot> = (0..20)
        .map(|index| TaskSnapshot {
            task_id: format!("task-{index}"),
            filename: format!("clip-{index}.mp4"),
            status: "paused".into(),
            ..Default::default()
        })
        .collect();
    let workbench = Workbench::new(tasks, 1, false, false, true).unwrap();
    let ui = &workbench.window;
    ui.show().unwrap();
    ui.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(1280., 900.),
    });
    slint::platform::update_timers_and_animations();

    // Start drag on row 0 and pull down across multiple rows.
    let start = slint::LogicalPosition::new(
        420.,
        ui.get_command_height() + ui.get_content_inset() + 36. + ui.get_row_height() / 2.,
    );
    let mid = slint::LogicalPosition::new(start.x, start.y + ui.get_row_height() * 2.5);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: start });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button: PointerEventButton::Left,
    });
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: mid });
    assert!(ui.get_box_selecting(), "drag should activate box selection");
    assert!(
        ui.get_selected_count() >= 2,
        "dragging across rows should select multiple tasks, got {}",
        ui.get_selected_count()
    );

    // Press Escape while still holding the left button.
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    assert!(!ui.get_box_selecting(), "Escape must cancel box selection");
    assert_eq!(ui.get_selected_count(), 0, "Escape must clear selection");
    let scroll_after_escape = ui.get_task_scroll_y();

    // Continuing to drag toward the bottom edge, ticking timers, and releasing must not
    // resurrect selection or auto-scroll the list.
    let edge = slint::LogicalPosition::new(420., 840.);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: edge });
    std::thread::sleep(std::time::Duration::from_millis(60));
    slint::platform::update_timers_and_animations();
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: edge,
        button: PointerEventButton::Left,
    });
    assert!(!ui.get_box_selecting());
    assert_eq!(
        ui.get_selected_count(),
        0,
        "moving/releasing after Escape must not resurrect selection"
    );
    assert_eq!(
        ui.get_task_scroll_y(),
        scroll_after_escape,
        "edge auto-scroll timer must stay stopped after Escape"
    );
}

#[test]
fn context_menu_allows_copy_url_and_gates_browser_refresh_by_kind_and_status() {
    let mut task = TaskSnapshot {
        task_id: "t-http".into(),
        url: "https://cdn.example.test/file.bin".into(),
        resource_kind: ResourceKind::File,
        status: "failed".into(),
        ..Default::default()
    };
    assert!(task_action_allowed(&task, "copy_url"));
    assert!(task_action_allowed(&task, "refresh_browser"));

    task.status = "paused".into();
    task.resource_kind = ResourceKind::Hls;
    assert!(task_action_allowed(&task, "refresh_browser"));

    task.resource_kind = ResourceKind::Dash;
    assert!(task_action_allowed(&task, "refresh_browser"));

    // Active or completed tasks cannot arm browser refresh.
    task.status = "downloading".into();
    assert!(!task_action_allowed(&task, "refresh_browser"));
    task.status = "completed".into();
    assert!(!task_action_allowed(&task, "refresh_browser"));

    // FTP cannot arm browser refresh.
    task.status = "failed".into();
    task.resource_kind = ResourceKind::Ftp;
    assert!(!task_action_allowed(&task, "refresh_browser"));
    task.resource_kind = ResourceKind::File;
    task.url = "ftp://files.example.test/archive.tar".into();
    assert!(!task_action_allowed(&task, "refresh_browser"));

    task.url.clear();
    assert!(!task_action_allowed(&task, "copy_url"));
}

#[test]
fn sort_arrows_select_all_and_drop_overlay_sync_on_workbench_window() {
    use slint::platform::{Key, PointerEventButton, WindowEvent};

    crate::offscreen::OffscreenPlatform::init_test();
    let a = TaskSnapshot {
        task_id: "t-a".into(),
        filename: "alpha.bin".into(),
        status: "paused".into(),
        ..Default::default()
    };
    let b = TaskSnapshot {
        task_id: "t-b".into(),
        filename: "beta.bin".into(),
        status: "paused".into(),
        ..Default::default()
    };
    let workbench = Workbench::new(vec![a, b], 1, false, true, true).unwrap();

    // Sort indicator tracks active column and direction.
    workbench.window.invoke_sort("name".into());
    assert_eq!(workbench.window.get_sort_column().as_str(), "name");
    assert!(!workbench.window.get_sort_descending());
    workbench.window.invoke_sort("name".into());
    assert_eq!(workbench.window.get_sort_column().as_str(), "name");
    assert!(workbench.window.get_sort_descending());
    // A third click on the same header returns to queue order (the only order that allows drag reorder).
    workbench.window.invoke_sort("name".into());
    assert_eq!(workbench.window.get_sort_column().as_str(), "queue");
    assert!(!workbench.window.get_sort_descending());

    // Header select-all syncs with selection state.
    assert!(!workbench.window.get_all_selected());
    workbench
        .window
        .invoke_key_command("select_all".into(), true, false);
    assert!(workbench.window.get_all_selected());
    assert_eq!(workbench.window.get_selected_count(), 2);
    workbench
        .window
        .invoke_select_row("t-a".into(), true, false);
    assert!(!workbench.window.get_all_selected());
    assert_eq!(workbench.window.get_selected_count(), 1);
    workbench.window.show().unwrap();
    workbench
        .window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    workbench
        .window
        .window()
        .dispatch_event(WindowEvent::Resized {
            size: slint::LogicalSize::new(1280., 900.),
        });
    slint::platform::update_timers_and_animations();
    // A partial selection becomes all selected on click, then clears on Space.
    let position = slint::LogicalPosition::new(
        workbench.window.get_sidebar_width() + workbench.window.get_content_inset() + 24.,
        workbench.window.get_command_height() + workbench.window.get_content_inset() + 18.,
    );
    for event in [
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    ] {
        workbench.window.window().dispatch_event(event);
    }
    assert!(workbench.window.get_all_selected());
    assert_eq!(workbench.window.get_selected_count(), 2);
    for event in [
        WindowEvent::KeyPressed { text: " ".into() },
        WindowEvent::KeyReleased { text: " ".into() },
    ] {
        workbench.window.window().dispatch_event(event);
    }
    assert!(!workbench.window.get_all_selected());
    assert_eq!(workbench.window.get_selected_count(), 0);
    workbench
        .window
        .invoke_select_row("t-a".into(), false, false);
    for event in [
        WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        },
        WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        },
    ] {
        workbench.window.window().dispatch_event(event);
    }
    assert!(!workbench.window.get_all_selected());
    assert_eq!(workbench.window.get_selected_count(), 0);

    // Drag-and-drop hover overlay toggles cleanly.
    assert!(!workbench.window.get_file_drop_hover());
    workbench.window.set_file_drop_hover(true);
    assert!(workbench.window.get_file_drop_hover());
    workbench.window.set_file_drop_hover(false);
    assert!(!workbench.window.get_file_drop_hover());
    workbench.window.hide().unwrap();
}

#[test]
fn rich_telemetry_populates_inspector_and_details_windows() {
    crate::offscreen::OffscreenPlatform::init_test();
    let task = TaskSnapshot {
        task_id: "tel-1".into(),
        filename: "ubuntu.iso".into(),
        url: "https://cdn.example.test/ubuntu.iso".into(),
        source_page_url: "https://releases.example.test/download".into(),
        resource_kind: ResourceKind::File,
        status: "downloading".into(),
        mirror_status: vec![
            hls_client::MirrorStatus {
                url: "https://m1.test/ubuntu.iso".into(),
                state: "active".into(),
                ..Default::default()
            },
            hls_client::MirrorStatus {
                url: "https://m2.test/ubuntu.iso".into(),
                state: "pending".into(),
                ..Default::default()
            },
            hls_client::MirrorStatus {
                url: "https://m3.test/ubuntu.iso".into(),
                state: "failed".into(),
                ..Default::default()
            },
        ],
        checksum_algorithm: "sha256".into(),
        checksum_verified: Some(true),
        ..Default::default()
    };

    let summary = summarize_task_telemetry(&task);
    assert_eq!(summary.mirror_summary, "镜像源 2/3 可用");
    assert_eq!(summary.checksum_badge, "SHA-256 校验通过");
    assert_eq!(summary.checksum_tone, "success");

    let mut risky = task.clone();
    risky.checksum_verified = Some(false);
    let risky_summary = summarize_task_telemetry(&risky);
    assert!(risky_summary.checksum_badge.contains("校验不匹配"));
    assert_eq!(risky_summary.checksum_tone, "fail");

    // Verify live binding into Inspector Drawer and DetailsWindow.
    let first = TaskSnapshot {
        task_id: "tel-0".into(),
        filename: "first.zip".into(),
        ..Default::default()
    };
    let workbench = Workbench::new(vec![first, task], 1, false, true, true).unwrap();
    workbench.state.borrow_mut().select("tel-0", false, false);
    workbench.state.borrow_mut().select("tel-1", true, false);
    workbench.window.set_inspector_open(true);
    workbench.render_inspector();
    assert_eq!(
        workbench.window.get_inspector_mirrors().as_str(),
        "镜像源 2/3 可用"
    );
    assert_eq!(
        workbench.window.get_inspector_checksum().as_str(),
        "SHA-256 校验通过"
    );

    workbench.open_details();
    {
        let details = workbench.details.borrow();
        let (id, details_win) = details.as_ref().expect("details window opened");
        assert_eq!(id, "tel-1");
        assert_eq!(
            details_win.get_mirror_telemetry().as_str(),
            "镜像源 2/3 可用"
        );
        assert_eq!(
            details_win.get_checksum_badge().as_str(),
            "SHA-256 校验通过"
        );
        assert_eq!(
            details_win.get_source_page_url().as_str(),
            "https://releases.example.test/download"
        );
        let _ = details_win.hide();
    }
    workbench.window.hide().unwrap();
}

#[test]
fn details_keeps_cookie_and_reports_failed_submissions_until_retry() {
    crate::offscreen::OffscreenPlatform::init_test();
    let task = TaskSnapshot {
        task_id: "paused".into(),
        status: "paused".into(),
        url: "https://example.test/file".into(),
        ..Default::default()
    };
    let ui = Workbench::new(vec![task], 1, true, false, true).unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    *ui.commands.borrow_mut() = tx;
    ui.open_task_details("paused".into());
    let details = ui.details.borrow();
    let (_, window) = details.as_ref().unwrap();
    window.set_cookie("sid=test".into());

    // The initial log request occupies the only slot.
    for action in ["refresh_url", "logs", "profile", "speed"] {
        window.set_footer_tone("info".into());
        window.invoke_action(action.into());
        assert_eq!(window.get_footer_tone(), "error");
        assert_eq!(window.get_footer_status(), ui.window.get_notice());
    }
    assert_eq!(window.get_cookie(), "sid=test");
    assert!(ui.details_requests.borrow().is_empty());

    rx.try_recv().unwrap();
    window.invoke_action("refresh_url".into());
    let WorkbenchJob::Request(request) = rx.try_recv().unwrap() else {
        panic!("expected refresh request")
    };
    let refresh_id = request.request_id().unwrap();
    assert!(matches!(
        *request,
        CorePipeRequest::Command {
            command: CoreCommand::RefreshTaskRequest { ref cookie, .. },
            ..
        } if cookie == "sid=test"
    ));
    // Cookie must stay intact until Core confirms acceptance.
    assert_eq!(window.get_cookie(), "sid=test");
    drop(details);

    // Unrelated background error must NOT clobber the details window footer.
    ui.response(CorePipeResponse::Error {
        request_id: Some(999_999),
        code: "unrelated_error".into(),
        message: "无关窗口错误".into(),
    });
    {
        let details = ui.details.borrow();
        let (_, window) = details.as_ref().unwrap();
        assert_eq!(window.get_footer_tone(), "info");
        assert_ne!(window.get_footer_status(), "无关窗口错误");
    }

    // Backend rejection preserves the user's pasted cookie and displays the error in details footer.
    ui.response(CorePipeResponse::Error {
        request_id: Some(refresh_id),
        code: "core_command_failed".into(),
        message: "地址不在允许的域名白名单中".into(),
    });
    {
        let details = ui.details.borrow();
        let (_, window) = details.as_ref().unwrap();
        assert_eq!(window.get_cookie(), "sid=test");
        assert_eq!(window.get_footer_tone(), "error");
        assert_eq!(window.get_footer_status(), "地址不在允许的域名白名单中");

        // Retry after fixing URL: backend acceptance clears the cookie and updates footer to success.
        window.invoke_action("refresh_url".into());
    }
    let WorkbenchJob::Request(retry_request) = rx.try_recv().unwrap() else {
        panic!("expected retry refresh request")
    };
    let retry_id = retry_request.request_id().unwrap();
    ui.response(CorePipeResponse::Events {
        request_id: retry_id,
        events: vec![],
    });
    {
        let details = ui.details.borrow();
        let (_, window) = details.as_ref().unwrap();
        assert!(window.get_cookie().is_empty());
        assert_eq!(window.get_footer_tone(), "success");
        assert!(window.get_footer_status().contains("已更新"));
        window.hide().unwrap();
    }
}

#[test]
fn batch_editor_live_wildcard_preview_updates_on_edit() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.open_editor("batch");
    let editor = workbench.editor.borrow();
    let editor = editor.as_ref().expect("batch editor opened");
    assert_eq!(
        editor.get_batch_preview().as_str(),
        crate::wildcard::DEFAULT_BATCH_HINT
    );
    assert!(!editor.get_batch_preview_active());

    editor.set_url("https://cdn.example.test/ep_[001-012].mp4".into());
    editor.invoke_url_edited(editor.get_url());
    assert!(editor.get_batch_preview_active());
    assert!(!editor.get_batch_preview_warning());
    assert!(editor.get_batch_preview().contains("将展开为 12 个任务"));

    editor.set_url("https://cdn.test/[1-3]\nhttps://cdn.test/2".into());
    editor.invoke_url_edited(editor.get_url());
    assert!(editor.get_batch_preview_warning());
    assert!(editor.get_batch_preview().contains("1 个重复"));

    editor.set_url("https://cdn.example.test/ep_[001-600].mp4".into());
    editor.invoke_url_edited(editor.get_url());
    assert!(editor.get_batch_preview_warning());
    let _ = editor.hide();
    workbench.window.hide().unwrap();
}

#[test]
fn batch_keeps_failures_and_duplicates_visible_after_a_success() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.open_editor("batch");
    let request_id = workbench.editor_id.get();
    let mut now = std::time::Instant::now();
    let mut replies = [
        CoreEvent::Error {
            code: "invalid_url".into(),
            message: "地址错误".into(),
        },
        CoreEvent::DuplicateOffered {
            task_id: "existing".into(),
            action: "open".into(),
            output_missing: false,
            message: "已存在".into(),
        },
        CoreEvent::TaskCreated {
            snapshot: TaskSnapshot {
                task_id: "created".into(),
                status: "queued".into(),
                ..Default::default()
            },
        },
    ]
    .into_iter();
    let response = execute_workbench_job(
        &mut Some(()),
        &mut now,
        std::time::Instant::now(),
        WorkbenchJob::Batch(
            request_id,
            (0..3)
                .map(|_| CoreCommand::CreateTask {
                    spec: TaskSpec::default(),
                })
                .collect(),
        ),
        || unreachable!(),
        |_, _| {
            Ok(CorePipeResponse::Events {
                request_id,
                events: vec![EventEnvelope {
                    sequence: 4 - replies.len() as u64,
                    event: replies.next().unwrap(),
                }],
            })
        },
        |_| unreachable!(),
    );
    workbench.response(response);
    let editor = workbench.editor.borrow();
    let editor = editor.as_ref().unwrap();
    assert!(editor.window().is_visible());
    assert_eq!(editor.get_result_tone(), "error");
    assert!(editor.get_result().contains("新增 1 项"));
    assert!(editor.get_result().contains("第 1 项：地址错误"));
    assert!(editor.get_result().contains("第 2 项：已存在"));
    assert!(workbench.state.borrow().tasks.contains_key("created"));
    editor.hide().unwrap();
}

#[test]
fn added_tasks_hidden_by_search_stay_filtered_until_show_all() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.window.invoke_filter("completed".into());
    workbench.window.set_query("manual".into());
    workbench.window.invoke_query_edited("manual".into());
    workbench.open_editor("batch");
    workbench.response(CorePipeResponse::Events {
        request_id: workbench.editor_id.get(),
        events: ["manual.pdf", "notes.txt"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| EventEnvelope {
                sequence: 2 + i as u64,
                event: CoreEvent::TaskCreated {
                    snapshot: TaskSnapshot {
                        task_id: name.into(),
                        filename: name.into(),
                        status: "queued".into(),
                        ..Default::default()
                    },
                },
            })
            .collect(),
    });
    assert!(workbench.state.borrow().visible.is_empty());
    assert_eq!(workbench.window.get_query(), "manual");
    assert!(workbench.window.get_notice_show_all());
    workbench.window.invoke_action("reset_filter".into());
    assert_eq!(workbench.state.borrow().visible.len(), 2);
    assert!(workbench.window.get_query().is_empty());
    assert!(workbench.window.get_notice().is_empty());
}

#[test]
fn replacing_a_probed_link_discards_suggestions_but_keeps_manual_choices() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.open_editor("new");
    let editor = workbench.editor.borrow().as_ref().unwrap().clone_strong();
    let url = "https://cdn.test/master.m3u8";
    assert!(apply_passive_clipboard_prefill(&editor, url));
    workbench.response(CorePipeResponse::Events {
        request_id: workbench.editor_id.get(),
        events: vec![EventEnvelope {
            sequence: 2,
            event: CoreEvent::ProbeResult {
                url: url.into(),
                resource_kind: ResourceKind::Hls,
                label: "HLS".into(),
                variants: vec![
                    StreamVariant {
                        kind: "video".into(),
                        name: "main".into(),
                        label: "HD".into(),
                        bandwidth: 1000000,
                        height: 720,
                    },
                    StreamVariant {
                        kind: "audio".into(),
                        name: "commentary".into(),
                        label: "解说".into(),
                        bandwidth: 0,
                        height: 0,
                    },
                ],
            },
        }],
    });
    assert_eq!(editor.get_variants().row_count(), 1);
    editor.set_audio_index(1);
    let spec = editor_spec(&editor, &workbench.editor_variants.borrow(), None).unwrap();
    assert_eq!(spec.preferred_audio, "commentary");
    editor.set_url("https://cdn.test/document.pdf".into());
    editor.invoke_url_edited(editor.get_url());
    let spec = editor_spec(&editor, &workbench.editor_variants.borrow(), None).unwrap();
    assert_eq!(spec.preferred_height, 0);
    assert!(spec.preferred_audio.is_empty());
    assert!(spec.filename.is_empty());
    assert_eq!(spec.resource_kind, ResourceKind::File);
    assert_eq!(editor.get_variants().row_count(), 0);
    editor.set_filename("lesson.mp4".into());
    editor.set_audio("en".into());
    editor.set_manual_kind(true);
    editor.set_kind("DASH".into());
    editor.set_url("https://media.test/stream".into());
    editor.invoke_url_edited(editor.get_url());
    assert_eq!(editor.get_filename(), "lesson.mp4");
    assert_eq!(editor.get_preferred_audio(), "en");
    assert_eq!(editor.get_kind(), "DASH");
    editor.hide().unwrap();
}

#[test]
fn passive_clipboard_url_prefill_accepts_single_supported_url_and_infers_filename() {
    crate::offscreen::OffscreenPlatform::init_test();

    assert_eq!(passive_clipboard_url_prefill(""), None);
    assert_eq!(passive_clipboard_url_prefill("just plain notes"), None);
    assert_eq!(
        passive_clipboard_url_prefill("https://a.test/1.zip\nhttps://a.test/2.zip"),
        None
    );
    assert_eq!(
        passive_clipboard_url_prefill(&format!("https://a.test/{}", "x".repeat(4100))),
        None
    );
    assert_eq!(passive_clipboard_url_prefill("javascript:alert(1)"), None);

    let (http_url, http_name) = passive_clipboard_url_prefill(
        "  https://cdn.example.test/releases/app%20setup-1.2.exe?sig=abc#dl  ",
    )
    .unwrap();
    assert_eq!(
        http_url,
        "https://cdn.example.test/releases/app%20setup-1.2.exe?sig=abc#dl"
    );
    assert_eq!(http_name, "app setup-1.2.exe");

    let (_, bare_path_name) =
        passive_clipboard_url_prefill("https://example.test/watch?v=42").unwrap();
    assert_eq!(bare_path_name, "");

    assert!(passive_clipboard_url_prefill("magnet:?xt=urn:btih:abc").is_none());

    let editor = TaskEditorWindow::new().unwrap();
    editor.set_mode("new".into());
    assert!(apply_passive_clipboard_prefill(
        &editor,
        "https://cdn.example.test/live/index.m3u8?token=xyz"
    ));
    assert_eq!(
        editor.get_url().as_str(),
        "https://cdn.example.test/live/index.m3u8?token=xyz"
    );
    assert_eq!(editor.get_filename().as_str(), "index.m3u8");
    assert_eq!(editor.get_kind().as_str(), "HLS");

    // Does not overwrite an already-populated URL or batch mode.
    assert!(!apply_passive_clipboard_prefill(
        &editor,
        "https://cdn.example.test/other.mp4"
    ));
}

#[test]
fn engine_online_and_dismissible_semantic_notices_track_ipc_health_and_expiry() {
    use std::time::{Duration, Instant};

    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    assert!(workbench.window.get_engine_online());
    assert_eq!(workbench.window.get_connection().as_str(), "下载引擎已连接");

    // Transport connection failure flips engine-online to false and shows an error notice
    // that does NOT auto-expire after 5s.
    workbench
        .exports
        .borrow_mut()
        .insert(99, PathBuf::from("tasks.csv"));
    workbench.response(CorePipeResponse::Error {
        request_id: Some(99),
        code: "ui_connection".into(),
        message: "命名管道连接中断".into(),
    });
    assert!(workbench.exports.borrow().is_empty());
    assert!(!workbench.window.get_engine_online());
    assert_eq!(
        workbench.window.get_connection().as_str(),
        "正在重连下载引擎…"
    );
    assert_eq!(workbench.window.get_notice_tone().as_str(), "error");
    assert_eq!(workbench.window.get_notice().as_str(), "命名管道连接中断");
    workbench.expire_notice_at(Instant::now() + Duration::from_secs(10));
    assert_eq!(workbench.window.get_notice().as_str(), "命名管道连接中断");

    // User clicking × dismisses the notice immediately.
    workbench.window.invoke_dismiss_notice();
    assert_eq!(workbench.window.get_notice().as_str(), "");

    // Receiving a valid snapshot restores engine-online = true.
    workbench.response(CorePipeResponse::Snapshot {
        request_id: 100,
        tasks: Vec::new(),
        latest_sequence: 2,
        browser_connected: true,
    });
    assert!(workbench.window.get_engine_online());
    assert_eq!(workbench.window.get_connection().as_str(), "下载引擎已连接");

    // Info and success notices auto-expire cleanly after 5 seconds.
    let t0 = Instant::now();
    workbench.show_notice_at("success", "已复制下载链接", t0);
    assert_eq!(workbench.window.get_notice_tone().as_str(), "success");
    workbench.expire_notice_at(t0 + Duration::from_secs(4));
    assert_eq!(workbench.window.get_notice().as_str(), "已复制下载链接");
    workbench.expire_notice_at(t0 + Duration::from_secs(5));
    assert_eq!(workbench.window.get_notice().as_str(), "");
}

#[test]
fn inspector_dock_shrinks_table_viewport_and_populates_logs() {
    crate::offscreen::OffscreenPlatform::init_test();
    let task = TaskSnapshot {
        task_id: "log-1".into(),
        filename: "manual.pdf".into(),
        url: "https://docs.example.test/manual.pdf".into(),
        status: "completed".into(),
        log_tail: vec!["[12:00:01] 连接建立".into(), "[12:00:03] 校验完成".into()],
        ..Default::default()
    };
    let workbench = Workbench::new(vec![task], 1, true, false, true).unwrap();
    assert_eq!(
        workbench.window.get_browser_status().as_str(),
        "浏览器已连接"
    );
    workbench.window.set_viewport_width(1400.0);
    let closed_viewport = workbench.table_viewport();
    assert!(!workbench.window.get_compact_task_rows());
    workbench.state.borrow_mut().select("log-1", false, false);
    workbench.window.set_inspector_open(true);
    workbench.window.invoke_inspector_opened();
    assert!(workbench.window.get_inspector_docked());
    let docked_viewport = workbench.table_viewport();
    assert!((closed_viewport - docked_viewport - 328.0).abs() < 1.0);
    assert_eq!(workbench.window.get_inspector_kind().as_str(), "document");
    assert!(workbench.window.get_inspector_logs().contains("校验完成"));
    assert!(workbench.window.get_can_clear_completed());
    workbench.window.set_viewport_width(560.0);
    workbench.window.invoke_viewport_resized(560.0);
    assert!(workbench.window.get_compact_task_rows());
    assert!(!workbench.window.get_inspector_docked());
    assert_eq!(workbench.state.borrow().selected.len(), 1);
    workbench.window.set_viewport_width(1400.0);
    workbench.window.set_inspector_open(false);
    workbench.window.invoke_viewport_resized(1400.0);
    assert!(!workbench.window.get_compact_task_rows());
}

#[test]
fn non_active_tasks_display_dash_speed_and_exclude_stale_speed_from_telemetry() {
    crate::offscreen::OffscreenPlatform::init_test();
    let completed = TaskSnapshot {
        task_id: "done-1".into(),
        filename: "archive.zip".into(),
        status: "completed".into(),
        speed_bytes_per_sec: 1024 * 1024,
        available_actions: vec!["open".into(), "open_folder".into(), "delete".into()],
        ..Default::default()
    };
    let paused = TaskSnapshot {
        task_id: "paused-1".into(),
        filename: "installer.exe".into(),
        status: "paused".into(),
        speed_bytes_per_sec: 512 * 1024,
        available_actions: vec!["resume".into(), "delete".into()],
        ..Default::default()
    };
    let active = TaskSnapshot {
        task_id: "run-1".into(),
        filename: "stream.mp4".into(),
        status: "downloading".into(),
        speed_bytes_per_sec: 2 * 1024 * 1024,
        available_actions: vec!["pause".into(), "cancel".into()],
        ..Default::default()
    };
    assert_eq!(row(&completed, false).speed.as_str(), "—");
    assert_eq!(row(&paused, false).speed.as_str(), "—");
    assert_eq!(row(&active, false).speed.as_str(), "2.0 MB/s");

    let workbench = Workbench::new(vec![completed, paused, active], 1, false, false, true).unwrap();
    assert!(!workbench
        .system
        .borrow()
        .as_ref()
        .unwrap()
        .has_allocated_windows());
    assert!(!workbench
        .cast
        .borrow()
        .as_ref()
        .unwrap()
        .has_allocated_window());
    assert_eq!(workbench.window.get_telemetry_speed().as_str(), "2.0 MB/s");

    // Context menu on non-media (.zip) hides media-only items and drag-file trap.
    workbench.state.borrow_mut().select("done-1", false, false);
    workbench.render_selection();
    let menu_actions: Vec<String> = workbench
        .window
        .get_task_menu()
        .iter()
        .map(|r| r.action.to_string())
        .collect();
    assert!(!menu_actions.contains(&"task:play".to_owned()));
    assert!(!menu_actions.contains(&"task:cast".to_owned()));
    assert!(!menu_actions.contains(&"task:drag_file".to_owned()));

    // Selecting a media task (.mp4) reveals media actions cleanly.
    workbench.state.borrow_mut().select("run-1", false, false);
    workbench.render_selection();
    let media_actions: Vec<String> = workbench
        .window
        .get_task_menu()
        .iter()
        .map(|r| r.action.to_string())
        .collect();
    assert!(media_actions.contains(&"task:play".to_owned()));
    assert!(media_actions.contains(&"task:cast".to_owned()));
}

#[test]
fn extract_curl_probe_url_parses_quoted_and_multiline_curl_commands() {
    assert_eq!(
        extract_curl_probe_url(
            "curl 'https://cdn.example.test/video/master.m3u8?token=abc' \\\n  -H 'Referer: https://site.example.test/' \\\n  -H 'Cookie: sid=1'"
        )
        .as_deref(),
        Some("https://cdn.example.test/video/master.m3u8?token=abc")
    );
    assert_eq!(
        extract_curl_probe_url(
            "curl.exe -X POST --url \"https://api.example.test/v1/file.mp4\" -d \"a=1\""
        )
        .as_deref(),
        Some("https://api.example.test/v1/file.mp4")
    );
    assert_eq!(
        extract_curl_probe_url("curl -H 'Referer: https://only-header.test'"),
        None
    );
}

#[test]
fn failed_load_settings_disarms_settings_and_queues_without_ghost_opening_later() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();

    // 1. Core error on LoadSettings for both settings and queues disarms open IDs.
    let (pending_tx, _pending_rx) = mpsc::sync_channel(2);
    *workbench.commands.borrow_mut() = pending_tx;
    workbench.action("settings");
    let failed_settings_id = workbench
        .settings_open_id
        .get()
        .expect("settings_open_id armed after LoadSettings request");
    workbench.action("queues");
    let failed_queues_id = workbench
        .queues_open_id
        .get()
        .expect("queues_open_id armed when settings_response is None");

    workbench.response(CorePipeResponse::Error {
        request_id: Some(failed_settings_id),
        code: "ui_connection".into(),
        message: "读取设置失败".into(),
    });
    assert!(workbench.settings_open_id.get().is_none());
    assert_eq!(workbench.window.get_notice_tone().as_str(), "error");
    assert_eq!(workbench.window.get_notice().as_str(), "读取设置失败");

    workbench.response(CorePipeResponse::Error {
        request_id: Some(failed_queues_id),
        code: "ui_connection".into(),
        message: "读取队列失败".into(),
    });
    assert!(workbench.queues_open_id.get().is_none());

    // Later unrelated Settings response (e.g., background SettingsChanged reload) must NOT
    // ghost-open SettingsWindow or QueueWindow.
    let unrelated_settings: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 999,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_enabled": false,
        "speed_limit_kib": 0,
        "download_dir": "D:/Downloads"
    }))
    .unwrap();
    workbench.response(unrelated_settings);
    assert!(
        workbench.settings.borrow().is_none(),
        "SettingsWindow must not ghost-open on unrelated Settings response"
    );
    assert!(
        workbench.queues.borrow().is_none(),
        "QueueWindow must not ghost-open on unrelated Settings response"
    );

    // 2. Enqueue failure (full/closed command channel) shows error notice and never arms open IDs.
    *workbench.settings_response.borrow_mut() = None;
    let (closed_tx, closed_rx) = mpsc::sync_channel(1);
    drop(closed_rx);
    *workbench.commands.borrow_mut() = closed_tx;

    workbench.clear_notice();
    workbench.action("settings");
    assert!(workbench.settings_open_id.get().is_none());
    assert_eq!(workbench.window.get_notice_tone().as_str(), "error");
    assert!(!workbench.window.get_notice().is_empty());

    workbench.clear_notice();
    workbench.action("queues");
    assert!(workbench.queues_open_id.get().is_none());
    assert_eq!(workbench.window.get_notice_tone().as_str(), "error");
    assert!(!workbench.window.get_notice().is_empty());

    let later_settings: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 1000,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_enabled": false,
        "speed_limit_kib": 0,
        "download_dir": "D:/Downloads"
    }))
    .unwrap();
    workbench.response(later_settings);
    assert!(workbench.settings.borrow().is_none());
    assert!(workbench.queues.borrow().is_none());

    // 3. Matching Settings response opens SettingsWindow cleanly and tracks transactional status.
    let (live_tx, live_rx) = mpsc::sync_channel(8);
    *workbench.commands.borrow_mut() = live_tx;
    workbench.action("settings");
    let open_id = workbench.settings_open_id.get().unwrap();
    assert!(matches!(
        live_rx.try_recv().unwrap(),
        WorkbenchJob::Request(req) if req.request_id() == Some(open_id)
    ));
    let open_response: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": open_id,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_enabled": false,
        "speed_limit_kib": 0,
        "download_dir": "D:/Downloads"
    }))
    .unwrap();
    workbench.response(open_response);
    let settings_window = workbench
        .settings
        .borrow()
        .as_ref()
        .expect("matching Settings response opens SettingsWindow")
        .window
        .clone_strong();
    assert_eq!(settings_window.get_status().as_str(), "");

    // Toggling a checkbox stages unsaved status without enqueuing instant StoreSettings.
    settings_window.invoke_edited("speed_limit_enabled".into(), "true".into());
    assert!(
        live_rx.try_recv().is_err(),
        "checkbox edit must not immediately dispatch StoreSettings"
    );
    assert_eq!(settings_window.get_status_tone().as_str(), "info");
    assert_eq!(
        settings_window.get_status().as_str(),
        "有未保存的更改，点击「保存设置」生效"
    );

    // Reverting back to original value clears unsaved status.
    settings_window.invoke_edited("speed_limit_enabled".into(), "false".into());
    assert_eq!(settings_window.get_status().as_str(), "");

    // Site rule add + edit also surfaces the transactional unsaved status.
    settings_window.invoke_site_rule_action(0, "add".into());
    assert_eq!(settings_window.get_status_tone().as_str(), "info");
    assert_eq!(
        settings_window.get_status().as_str(),
        "有未保存的更改，点击「保存设置」生效"
    );
    settings_window.invoke_site_rule_edited(0, "host".into(), "example.com".into());
    assert_eq!(
        settings_window.get_status().as_str(),
        "有未保存的更改，点击「保存设置」生效"
    );

    let _ = settings_window.hide();
    workbench.window.hide().unwrap();
}

#[test]
fn batch_pipe_disconnect_resets_client_sets_offline_and_reconnects_automatically() {
    use std::time::{Duration, Instant};

    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();

    let t0 = Instant::now();
    let mut client: Option<usize> = Some(1);
    let mut last_request = t0;
    let mut next_conn = 2usize;

    // 1. Failure at index 0 returns CorePipeResponse::Error(ui_connection), drops client,
    // and does NOT refresh last_request.
    let t1 = t0 + Duration::from_secs(10);
    let first_item_failed = execute_workbench_job(
        &mut client,
        &mut last_request,
        t1,
        WorkbenchJob::Batch(
            41,
            vec![
                CoreCommand::TaskAction {
                    task_id: "t-1".into(),
                    action: "pause".into(),
                },
                CoreCommand::TaskAction {
                    task_id: "t-2".into(),
                    action: "pause".into(),
                },
            ],
        ),
        || {
            let id = next_conn;
            next_conn += 1;
            Ok(id)
        },
        |_, _| Err("管道已断开".into()),
        |_| unreachable!(),
    );
    assert!(
        client.is_none(),
        "dead pipe must be cleared on index 0 failure"
    );
    assert_eq!(
        last_request, t0,
        "failed batch must not refresh idle timer on dead pipe"
    );
    assert!(matches!(
        first_item_failed,
        CorePipeResponse::Error {
            request_id: Some(41),
            ref code,
            ref message,
        } if code == "ui_connection" && message.contains("管道已断开")
    ));
    workbench.response(first_item_failed);
    assert!(!workbench.window.get_engine_online());
    assert_eq!(workbench.window.get_notice_tone().as_str(), "error");

    // 2. Next batch automatically reconnects; simulate disconnect mid-batch (index 1 > 0).
    let t2 = t0 + Duration::from_secs(15);
    let mut seen_conns = Vec::new();
    let mid_batch_failed = execute_workbench_job(
        &mut client,
        &mut last_request,
        t2,
        WorkbenchJob::Batch(
            42,
            vec![
                CoreCommand::TaskAction {
                    task_id: "t-1".into(),
                    action: "resume".into(),
                },
                CoreCommand::TaskAction {
                    task_id: "t-2".into(),
                    action: "resume".into(),
                },
                CoreCommand::TaskAction {
                    task_id: "t-3".into(),
                    action: "resume".into(),
                },
            ],
        ),
        || {
            let id = next_conn;
            next_conn += 1;
            Ok(id)
        },
        |conn, req| {
            seen_conns.push(*conn);
            match req {
                CorePipeRequest::Command {
                    command: CoreCommand::TaskAction { task_id, .. },
                    ..
                } if task_id == "t-1" => Ok(CorePipeResponse::Events {
                    request_id: 42,
                    events: vec![EventEnvelope {
                        sequence: 5,
                        event: CoreEvent::Toast {
                            level: hls_client::ToastLevel::Info,
                            message: "已继续".into(),
                        },
                    }],
                }),
                _ => Err("写入中途断开".into()),
            }
        },
        |_| unreachable!(),
    );
    assert_eq!(
        seen_conns,
        vec![2, 2],
        "reconnected to conn 2 and stopped at item 2"
    );
    assert!(
        client.is_none(),
        "mid-batch failure must drop dead pipe immediately"
    );
    assert_eq!(
        last_request, t0,
        "mid-batch failure must not refresh last_request"
    );

    // Restore online first to verify mid-batch Events(ui_connection) flips it back offline!
    workbench.set_engine_online(true);
    workbench.response(mid_batch_failed);
    assert!(
        !workbench.window.get_engine_online(),
        "Events containing CoreEvent::Error(ui_connection) must mark engine offline"
    );
    assert_eq!(workbench.window.get_notice_tone().as_str(), "error");
    assert!(workbench.window.get_notice().contains("写入中途断开"));

    // 3. Subsequent batch reconnects cleanly onto conn 3 and restores online state.
    let t3 = t0 + Duration::from_secs(20);
    let recovered = execute_workbench_job(
        &mut client,
        &mut last_request,
        t3,
        WorkbenchJob::Batch(
            43,
            vec![CoreCommand::TaskAction {
                task_id: "t-2".into(),
                action: "resume".into(),
            }],
        ),
        || {
            let id = next_conn;
            next_conn += 1;
            Ok(id)
        },
        |conn, _| {
            assert_eq!(*conn, 3);
            Ok(CorePipeResponse::Events {
                request_id: 43,
                events: Vec::new(),
            })
        },
        |_| unreachable!(),
    );
    assert_eq!(client, Some(3));
    assert_eq!(last_request, t3);
    workbench.response(recovered);
    assert!(workbench.window.get_engine_online());
    workbench.window.hide().unwrap();
}

#[test]
fn handoff_editor_preserves_offer_context_submits_accept_handoff_and_rejects_when_abandoned() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel(16);
    let (editor_tx, editor_rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = cmd_tx;
    *workbench.editor_commands.borrow_mut() = editor_tx;

    let offer = hls_client::ResourceOffer {
        handoff_id: "handoff-m8-2".into(),
        url: "https://cdn.example.test/videos/720p.m3u8?sig=1".into(),
        resource_kind: ResourceKind::Hls,
        source_page_url: "https://watch.example.test/course/42".into(),
        credential_ref: Some("cred-sec-1".into()),
        replay_context_ref: Some("replay-ctx-1".into()),
        request_method: "GET".into(),
        mime_type: "application/vnd.apple.mpegurl".into(),
        size: 104_857_600,
        preferred_bandwidth: 3_200_000,
        preferred_height: 720,
        preferred_variant_id: "v720".into(),
        audio_url: String::new(),
        resource_key: "rk-course-42".into(),
        ..Default::default()
    };

    workbench.open_editor_from_offer(&offer, "course-42.mp4", "D:/Media", "default");
    assert!(
        matches!(
            cmd_rx.try_recv(),
            Ok(WorkbenchJob::Request(req)) if matches!(*req, CorePipeRequest::LoadSettings { .. })
        ),
        "opening handoff editor before settings arrive must retry LoadSettings"
    );
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        assert_eq!(editor.get_variants().row_count(), 1);
        assert_eq!(editor.get_variant_index(), 0);

        // Exact URL preserves full stream/resource metadata + credentials + variant.
        let exact_spec = editor_spec(
            editor,
            &workbench.editor_variants.borrow(),
            workbench.editor_handoff.borrow().as_ref(),
        )
        .unwrap();
        assert_eq!(exact_spec.source_page_url, offer.source_page_url);
        assert_eq!(exact_spec.credential_ref.as_deref(), Some("cred-sec-1"));
        assert_eq!(
            exact_spec.replay_context_ref.as_deref(),
            Some("replay-ctx-1")
        );
        assert_eq!(exact_spec.mime_type, "application/vnd.apple.mpegurl");
        assert_eq!(exact_spec.resource_key, "rk-course-42");
        assert_eq!(exact_spec.expected_size, Some(104_857_600));
        assert_eq!(exact_spec.preferred_variant_id, "v720");
        assert_eq!(exact_spec.preferred_height, 720);
        assert_eq!(exact_spec.preferred_bandwidth, 3_200_000);

        // Same HTTP(S) origin with explicit default port 443 and changed path keeps credentials,
        // while dropping exact-URL-only stream metadata.
        editor.set_url("HTTPS://CDN.EXAMPLE.TEST:443/videos/1080p.m3u8?sig=2".into());
        let same_origin_spec = editor_spec(
            editor,
            &workbench.editor_variants.borrow(),
            workbench.editor_handoff.borrow().as_ref(),
        )
        .unwrap();
        assert_eq!(same_origin_spec.source_page_url, offer.source_page_url);
        assert_eq!(
            same_origin_spec.credential_ref.as_deref(),
            Some("cred-sec-1")
        );
        assert_eq!(
            same_origin_spec.replay_context_ref.as_deref(),
            Some("replay-ctx-1")
        );
        assert!(same_origin_spec.resource_key.is_empty());
        assert_eq!(same_origin_spec.expected_size, None);
        assert_eq!(same_origin_spec.preferred_height, 0);

        // Cross-origin URL must NEVER inherit browser credentials/replay context.
        editor.set_url("https://mirror.other.example/videos/1080p.m3u8".into());
        let cross_origin_spec = editor_spec(
            editor,
            &workbench.editor_variants.borrow(),
            workbench.editor_handoff.borrow().as_ref(),
        )
        .unwrap();
        assert_eq!(cross_origin_spec.source_page_url, offer.source_page_url);
        assert_eq!(cross_origin_spec.credential_ref, None);
        assert_eq!(cross_origin_spec.replay_context_ref, None);

        // Restore exact URL, tweak concurrency & start_paused, and submit "create".
        editor.set_url(offer.url.clone().into());
        editor.set_concurrency(8);
        editor.set_start_paused(true);
    }
    workbench.editor_action("create");

    // Batch([AcceptHandoff { spec_override: Some(...) }]).
    let batch_job = editor_rx.try_recv().expect("AcceptHandoff batch");
    match batch_job {
        WorkbenchJob::Batch(req_id, mut cmds) => {
            assert_eq!(req_id, workbench.editor_id.get());
            assert_eq!(cmds.len(), 1);
            match cmds.remove(0) {
                CoreCommand::AcceptHandoff {
                    handoff_id,
                    filename,
                    download_dir,
                    trusted_ui,
                    start_paused,
                    spec_override,
                    ..
                } => {
                    assert_eq!(handoff_id, "handoff-m8-2");
                    assert_eq!(filename, "course-42.mp4");
                    assert_eq!(download_dir, "D:/Media");
                    assert!(trusted_ui);
                    assert!(start_paused);
                    let spec = spec_override.expect("spec_override populated");
                    assert_eq!(spec.concurrency, 8);
                    assert_eq!(spec.credential_ref.as_deref(), Some("cred-sec-1"));
                    assert_eq!(spec.preferred_variant_id, "v720");
                }
                other => panic!("expected AcceptHandoff, got {other:?}"),
            }
        }
        _ => panic!("expected WorkbenchJob::Batch"),
    }

    // TaskCreated clears editor_handoff so closing/hiding does NOT send RejectHandoff.
    let created_id = workbench.editor_id.get();
    workbench.response(CorePipeResponse::Events {
        request_id: created_id,
        events: vec![EventEnvelope {
            sequence: 10,
            event: CoreEvent::TaskCreated {
                snapshot: TaskSnapshot {
                    task_id: "task-m8-2".into(),
                    ..Default::default()
                },
            },
        }],
    });
    assert!(workbench.editor_handoff.borrow().is_none());
    assert!(
        cmd_rx.try_recv().is_err(),
        "accepted handoff must not emit RejectHandoff on hide"
    );

    // Abandoning an unaccepted handoff via "close" sends RejectHandoff once.
    let mut abandoned = offer.clone();
    abandoned.handoff_id = "handoff-abandoned".into();
    abandoned.audio_url = "https://cdn.example.test/videos/audio.m4s".into();
    workbench.open_editor_from_offer(&abandoned, "dash.mp4", "D:/Media", "default");
    assert!(
        matches!(
            cmd_rx.try_recv(),
            Ok(WorkbenchJob::Request(req)) if matches!(*req, CorePipeRequest::LoadSettings { .. })
        ),
        "opening abandoned handoff editor before settings arrive must retry LoadSettings"
    );
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        let dash_spec = editor_spec(
            editor,
            &workbench.editor_variants.borrow(),
            workbench.editor_handoff.borrow().as_ref(),
        )
        .unwrap();
        assert_eq!(dash_spec.audio_url, abandoned.audio_url);
        assert_eq!(
            dash_spec.expected_size, None,
            "separate audio_url must not pin video-only size as expected_size"
        );
    }
    workbench.editor_action("close");
    match cmd_rx
        .try_recv()
        .expect("RejectHandoff sent on editor close")
    {
        WorkbenchJob::Request(req) => assert!(matches!(
            *req,
            CorePipeRequest::Command {
                command: CoreCommand::RejectHandoff {
                    ref handoff_id,
                    suppress_site_kind: false,
                },
                ..
            } if handoff_id == "handoff-abandoned"
        )),
        _ => panic!("expected RejectHandoff command"),
    }

    // Switching mode to "batch" and submitting "create" prepends RejectHandoff cleanly.
    let mut superseded = offer;
    superseded.handoff_id = "handoff-superseded".into();
    workbench.open_editor_from_offer(&superseded, "ep.mp4", "D:/Media", "default");
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        editor.set_mode("batch".into());
        editor.set_url("https://cdn.example.test/ep_[1-2].mp4".into());
    }
    workbench.editor_action("create");
    match editor_rx.try_recv().unwrap() {
        WorkbenchJob::Batch(_, cmds) => {
            assert_eq!(cmds.len(), 3);
            assert!(matches!(
                &cmds[0],
                CoreCommand::RejectHandoff {
                    handoff_id,
                    suppress_site_kind: false,
                } if handoff_id == "handoff-superseded"
            ));
            assert!(matches!(&cmds[1], CoreCommand::CreateTask { .. }));
            assert!(matches!(&cmds[2], CoreCommand::CreateTask { .. }));
        }
        _ => panic!("expected batch with prepended RejectHandoff"),
    }
    assert!(workbench.editor_handoff.borrow().is_none());
    workbench.window.hide().unwrap();
}

#[test]
fn speed_limit_toggle_rolls_back_on_error_queue_save_syncs_and_power_toast_clears_banner() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();

    // Seed initial settings (speed limit off, 512 KiB/s; default queue only).
    let initial_settings: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 1,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_enabled": false,
        "speed_limit_kib": 512,
        "download_dir": "D:/Downloads",
        "queue_profiles": [
            {"id": "default", "name": "默认队列", "priority": 0}
        ]
    }))
    .unwrap();
    workbench.response(initial_settings);
    assert!(!workbench.window.get_speed_limit_enabled());
    assert_eq!(
        workbench.window.get_speed_limit_label().as_str(),
        "全局限速：关"
    );

    // 1. Full/closed command channel must NOT flip optimistic speed limit pill.
    let (closed_tx, closed_rx) = mpsc::sync_channel(1);
    drop(closed_rx);
    *workbench.commands.borrow_mut() = closed_tx;
    workbench.action("toggle_speed_limit");
    assert!(!workbench.window.get_speed_limit_enabled());
    assert_eq!(
        workbench.window.get_speed_limit_label().as_str(),
        "全局限速：关"
    );

    // 2. Enqueued toggle flips pill optimistically, ignores older unrelated Settings,
    // and rolls back cleanly if StoreSettings fails.
    let (live_tx, live_rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = live_tx;
    workbench.action("toggle_speed_limit");
    assert!(workbench.window.get_speed_limit_enabled());
    assert_eq!(
        workbench.window.get_speed_limit_label().as_str(),
        "全局限速：512 KB/s"
    );
    let toggle_req_id = match live_rx.try_recv().unwrap() {
        WorkbenchJob::Request(req) => req.request_id().unwrap(),
        _ => panic!("expected StoreSettings"),
    };

    // Older background LoadSettings arrives before toggle_req_id: must NOT clobber pill!
    let stale_settings: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": toggle_req_id - 1,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_enabled": false,
        "speed_limit_kib": 512,
        "download_dir": "D:/Downloads"
    }))
    .unwrap();
    workbench.response(stale_settings);
    assert!(workbench.window.get_speed_limit_enabled());

    // StoreSettings fails -> rolls pill back to disabled (512 KiB/s).
    workbench.response(CorePipeResponse::Error {
        request_id: Some(toggle_req_id),
        code: "ui_connection".into(),
        message: "保存限速失败".into(),
    });
    assert!(!workbench.window.get_speed_limit_enabled());
    assert_eq!(
        workbench.window.get_speed_limit_label().as_str(),
        "全局限速：关"
    );
    assert_eq!(workbench.window.get_speed_limit_kib(), 512);

    // 3. QueueEditor mid-save reopen preserves in-flight profiles + busy state, and
    // completed save refreshes live QueueEditor profiles via receive_saved_profiles.
    workbench.open_queues();
    let queue_win = workbench
        .queues
        .borrow()
        .as_ref()
        .unwrap()
        .window
        .clone_strong();
    queue_win.invoke_action("add".into());
    queue_win.set_queue_name("夜间队列".into());
    queue_win.invoke_action("save".into());
    assert!(queue_win.get_busy());
    let save_req_id = match live_rx.try_recv().unwrap() {
        WorkbenchJob::Request(req) => req.request_id().unwrap(),
        _ => panic!("expected queue StoreSettings"),
    };

    // Reopen queues while save is still in flight -> keeps "夜间队列" & busy=true!
    workbench.open_queues();
    {
        let reopened = workbench.queues.borrow();
        let reopened = reopened.as_ref().unwrap();
        assert!(reopened.window.get_busy());
        let names: Vec<String> = reopened
            .window
            .get_profiles()
            .iter()
            .map(String::from)
            .collect();
        assert_eq!(names, vec!["默认队列", "夜间队列"]);
    }

    // Core returns canonicalized Settings for save_req_id -> live QueueEditor updates!
    let saved_settings: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": save_req_id,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_enabled": false,
        "speed_limit_kib": 512,
        "download_dir": "D:/Downloads",
        "queue_profiles": [
            {"id": "default", "name": "默认队列", "priority": 0},
            {"id": "night", "name": "夜间低速队列", "priority": 5}
        ]
    }))
    .unwrap();
    workbench.response(saved_settings);
    {
        let synced = workbench.queues.borrow();
        let synced = synced.as_ref().unwrap();
        assert!(!synced.window.get_busy());
        assert_eq!(synced.window.get_status().as_str(), "队列已保存");
        let names: Vec<String> = synced
            .window
            .get_profiles()
            .iter()
            .map(String::from)
            .collect();
        assert_eq!(names, vec!["默认队列", "夜间低速队列"]);
        let _ = synced.window.hide();
    }

    // 4. PowerActionPending + cancellation Toast clears Workbench power banner.
    workbench.apply(&EventEnvelope {
        sequence: 20,
        event: CoreEvent::PowerActionPending {
            action: "shutdown".into(),
            title: "队列已完成".into(),
            delay_seconds: 60,
        },
    });
    assert!(workbench.window.get_power_action_pending());
    workbench.apply(&EventEnvelope {
        sequence: 21,
        event: CoreEvent::PowerActionCleared {
            message: "已取消完成后电源动作".into(),
        },
    });
    assert!(!workbench.window.get_power_action_pending());

    // 5. UpdateInstallResult routes into SystemTools and opens the Updates surface.
    assert!(!workbench.system.borrow().as_ref().unwrap().keeps_ui_alive());
    workbench.apply(&EventEnvelope {
        sequence: 22,
        event: CoreEvent::UpdateInstallResult {
            latest: "10.2.0".into(),
            status: "failed".into(),
            exit_code: 1,
            message: "安装失败".into(),
            install_log: r"C:\Temp\install.log".into(),
        },
    });
    assert!(workbench.system.borrow().as_ref().unwrap().keeps_ui_alive());
    workbench.window.hide().unwrap();
}

#[test]
fn handoff_editor_duplicate_retry_reused_task_close_and_rapid_speed_limit_toggle_baseline() {
    use hls_client::{
        CoreCommand, CoreEvent, CorePipeRequest, CorePipeResponse, EventEnvelope, ResourceKind,
        ResourceOffer, TaskSnapshot,
    };
    use slint::ComponentHandle;
    use std::sync::mpsc;

    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (live_tx, live_rx) = mpsc::sync_channel(16);
    let (editor_tx, editor_rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = live_tx;
    *workbench.editor_commands.borrow_mut() = editor_tx;

    // 1. BUG-T5-3: Rapid double toggle where BOTH requests fail rolls back to original confirmed baseline (false, 0).
    workbench.sync_speed_limit_pill(false, 0);
    workbench.action("toggle_speed_limit");
    let req1 = match live_rx.try_recv().unwrap() {
        WorkbenchJob::Request(req) => req.request_id().unwrap(),
        _ => panic!("expected req1"),
    };
    assert!(workbench.window.get_speed_limit_enabled());
    assert_eq!(workbench.window.get_speed_limit_kib(), 1024);

    // Second click while req1 is still in flight -> optimistic UI flips to (false, 1024), baseline stays (false, 0)!
    workbench.action("toggle_speed_limit");
    let req2 = match live_rx.try_recv().unwrap() {
        WorkbenchJob::Request(req) => req.request_id().unwrap(),
        _ => panic!("expected req2"),
    };
    assert!(!workbench.window.get_speed_limit_enabled());
    workbench.response(CorePipeResponse::Error {
        request_id: Some(req1),
        code: "store_failed".into(),
        message: "第一次保存失败".into(),
    });
    workbench.response(CorePipeResponse::Error {
        request_id: Some(req2),
        code: "store_failed".into(),
        message: "第二次保存失败".into(),
    });
    assert!(!workbench.window.get_speed_limit_enabled());
    assert_eq!(workbench.window.get_speed_limit_kib(), 0);

    // 2. BUG-T5-1: Handoff in TaskEditorWindow encountering `DuplicateOffered` stays open with offer intact;
    //    subsequent `TaskUpdated` + `HandoffResolved` closes editor without sending `RejectHandoff`.
    let offer = ResourceOffer {
        handoff_id: "handoff-dup-editor".into(),
        url: "https://cdn.example.test/archive.zip".into(),
        resource_kind: ResourceKind::File,
        filename: "archive.zip".into(),
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer, "archive.zip", "D:/Downloads", "default");
    let editor_req_id = workbench.editor_id.get();
    workbench.editor_action("create");
    let _batch1 = editor_rx.try_recv().unwrap();

    workbench.response(CorePipeResponse::Events {
        request_id: editor_req_id,
        events: vec![EventEnvelope {
            sequence: 10,
            event: CoreEvent::DuplicateOffered {
                task_id: "task-existing".into(),
                action: "open".into(),
                output_missing: false,
                message: "已有相同链接任务".into(),
            },
        }],
    });
    assert!(
        workbench.editor_handoff.borrow().is_some(),
        "DuplicateOffered must preserve editor_handoff so user can tick allow_duplicate and retry"
    );
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        assert!(editor.window().is_visible());
        assert!(editor.get_result().as_str().contains("允许重复下载"));
    }

    // Now simulate reusing a paused task (`TaskUpdated` + `HandoffResolved`) -> editor closes and clears `editor_handoff`!
    workbench.response(CorePipeResponse::Events {
        request_id: editor_req_id,
        events: vec![
            EventEnvelope {
                sequence: 11,
                event: CoreEvent::TaskUpdated {
                    snapshot: TaskSnapshot {
                        task_id: "task-existing".into(),
                        status: "downloading".into(),
                        ..Default::default()
                    },
                },
            },
            EventEnvelope {
                sequence: 12,
                event: CoreEvent::HandoffResolved {
                    handoff_id: "handoff-dup-editor".into(),
                    task_id: Some("task-existing".into()),
                },
            },
        ],
    });
    assert!(workbench.editor_handoff.borrow().is_none());
    assert!(!workbench
        .editor
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    // Closing editor afterwards must NOT emit `RejectHandoff`!
    workbench.editor_action("close");
    assert!(
        !std::iter::from_fn(|| live_rx.try_recv().ok()).any(|job| matches!(
            job,
            WorkbenchJob::Request(req)
                if matches!(*req, CorePipeRequest::Command { command: CoreCommand::RejectHandoff { .. }, .. })
        ))
    );
    workbench.window.hide().unwrap();
}

#[test]
fn task_editor_title_bar_close_hides_editor_and_reopen_starts_fresh() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.open_editor("new");
    let editor = workbench.editor.borrow().as_ref().unwrap().clone_strong();
    editor.set_url("https://example.invalid/file.mp4".into());
    editor.set_cookie("synthetic=value".into());
    editor
        .window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    assert!(!editor.window().is_visible());
    assert!(editor.get_cookie().is_empty());

    workbench.open_editor("new");
    let reopened = workbench.editor.borrow();
    let reopened = reopened.as_ref().unwrap();
    assert!(reopened.window().is_visible());
    assert!(reopened.get_url().is_empty());
}

#[test]
fn closing_editor_during_inflight_accept_handoff_never_races_reject_and_cleans_up_on_failure() {
    use hls_client::{
        CoreCommand, CoreEvent, CorePipeRequest, CorePipeResponse, EventEnvelope, ResourceKind,
        ResourceOffer, TaskSnapshot,
    };
    use slint::ComponentHandle;
    use std::sync::mpsc;

    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (cmd_tx, cmd_rx) = mpsc::sync_channel(16);
    let (editor_tx, editor_rx) = mpsc::sync_channel(16);
    *workbench.commands.borrow_mut() = cmd_tx;
    *workbench.editor_commands.borrow_mut() = editor_tx;

    // 1. AcceptHandoff in flight + user clicks "关闭" ("close"), then AcceptHandoff succeeds:
    //    ZERO RejectHandoff may be sent on `commands`!
    let offer_ok = ResourceOffer {
        handoff_id: "handoff-inflight-ok".into(),
        url: "https://cdn.example.test/lecture-1.mp4".into(),
        resource_kind: ResourceKind::File,
        filename: "lecture-1.mp4".into(),
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer_ok, "lecture-1.mp4", "D:/Media", "default");
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(WorkbenchJob::Request(req)) if matches!(*req, CorePipeRequest::LoadSettings { .. })
    ));
    let req_ok = workbench.editor_id.get();
    workbench.editor_action("create");
    let _accept = editor_rx.try_recv().expect("AcceptHandoff batch");

    // Close while busy/in-flight -> must NOT enqueue concurrent RejectHandoff!
    workbench.editor_action("close");
    assert!(
        cmd_rx.try_recv().is_err(),
        "closing editor while AcceptHandoff is in flight must not dispatch concurrent RejectHandoff"
    );
    assert!(!workbench
        .editor
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());

    // AcceptHandoff finishes successfully -> still zero RejectHandoff!
    workbench.response(CorePipeResponse::Events {
        request_id: req_ok,
        events: vec![EventEnvelope {
            sequence: 30,
            event: CoreEvent::TaskCreated {
                snapshot: TaskSnapshot {
                    task_id: "task-inflight-ok".into(),
                    ..Default::default()
                },
            },
        }],
    });
    assert!(cmd_rx.try_recv().is_err());

    // 2. AcceptHandoff in flight + user closes editor, then AcceptHandoff FAILS (DuplicateOffered):
    //    RejectHandoff is dispatched deterministically AFTER AcceptHandoff settles so the handoff is not orphaned!
    let offer_fail = ResourceOffer {
        handoff_id: "handoff-inflight-fail".into(),
        url: "https://cdn.example.test/lecture-2.mp4".into(),
        resource_kind: ResourceKind::File,
        filename: "lecture-2.mp4".into(),
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer_fail, "lecture-2.mp4", "D:/Media", "default");
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(WorkbenchJob::Request(req)) if matches!(*req, CorePipeRequest::LoadSettings { .. })
    ));
    let req_fail = workbench.editor_id.get();
    workbench.editor_action("create");
    let _accept2 = editor_rx.try_recv().unwrap();

    // User closes window while AcceptHandoff is still in flight -> no race yet!
    workbench.editor_action("close");
    assert!(cmd_rx.try_recv().is_err());

    // AcceptHandoff returns DuplicateOffered failure -> deterministic post-settlement RejectHandoff!
    workbench.response(CorePipeResponse::Events {
        request_id: req_fail,
        events: vec![EventEnvelope {
            sequence: 31,
            event: CoreEvent::DuplicateOffered {
                task_id: "task-dup".into(),
                action: "open".into(),
                output_missing: false,
                message: "重复任务".into(),
            },
        }],
    });
    match cmd_rx
        .try_recv()
        .expect("post-failure cleanup RejectHandoff dispatched")
    {
        WorkbenchJob::Request(req) => assert!(matches!(
            *req,
            CorePipeRequest::Command {
                command: CoreCommand::RejectHandoff {
                    ref handoff_id,
                    suppress_site_kind: false,
                },
                ..
            } if handoff_id == "handoff-inflight-fail"
        )),
        _ => panic!("expected RejectHandoff request"),
    }

    // 3. ProbeUrl in flight (NOT AcceptHandoff) + user closes editor -> immediately rejects handoff!
    let offer_probe = ResourceOffer {
        handoff_id: "handoff-probe-only".into(),
        url: "https://cdn.example.test/master.m3u8".into(),
        resource_kind: ResourceKind::Hls,
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer_probe, "stream.mp4", "D:/Media", "default");
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(WorkbenchJob::Request(req)) if matches!(*req, CorePipeRequest::LoadSettings { .. })
    ));
    workbench.editor_action("probe");
    let _probe = editor_rx.try_recv().expect("ProbeUrl job");
    workbench.editor_action("close");
    match cmd_rx
        .try_recv()
        .expect("closing during ProbeUrl must reject unaccepted handoff immediately")
    {
        WorkbenchJob::Request(req) => assert!(matches!(
            *req,
            CorePipeRequest::Command {
                command: CoreCommand::RejectHandoff {
                    ref handoff_id,
                    suppress_site_kind: false,
                },
                ..
            } if handoff_id == "handoff-probe-only"
        )),
        _ => panic!("expected RejectHandoff request"),
    }
    workbench.window.hide().unwrap();
}

#[test]
fn connection_pill_sums_running_tasks_and_falls_back_to_default_when_idle() {
    use super::connection_pill;
    use hls_client::TaskSnapshot;

    let task = |status: &str, active: u32, cap: u32| TaskSnapshot {
        status: status.into(),
        active_workers: active,
        max_workers: cap,
        ..Default::default()
    };
    let running = [
        task("downloading", 8, 12),
        task("downloading", 4, 12),
        task("paused", 0, 16),
        task("merging", 0, 8),
    ];
    assert_eq!(
        connection_pill(running.iter(), 12),
        ("12/24".to_string(), false)
    );
    // A snapshot without a recorded cap counts the default concurrency.
    let legacy = [task("recording", 2, 0)];
    assert_eq!(
        connection_pill(legacy.iter(), 6),
        ("2/6".to_string(), false)
    );
    let idle = [task("completed", 0, 12), task("queued", 0, 12)];
    assert_eq!(connection_pill(idle.iter(), 12), ("0/12".to_string(), true));
}

#[test]
fn row_note_explains_failure_scheduled_pause_and_missing_file() {
    let mut task = TaskSnapshot {
        status: "failed".into(),
        error_message: Some("\n  HTTP 403 Forbidden\n详细堆栈".into()),
        ..Default::default()
    };
    assert_eq!(row_note(&task), "HTTP 403 Forbidden");
    task.error_message = None;
    task.http_status = Some(404);
    assert_eq!(row_note(&task), "HTTP 404");
    task.http_status = None;
    assert_eq!(row_note(&task), "");

    task.status = "paused".into();
    assert_eq!(row_note(&task), "");
    task.stage = "skipped_existing".into();
    assert!(row_note(&task).contains("已跳过"));
    task.stage.clear();
    task.paused_by_schedule = true;
    assert_eq!(row_note(&task), "按计划暂停");

    task.status = "completed".into();
    assert_eq!(row_note(&task), "");
    task.output_missing = true;
    assert_eq!(row_note(&task), "文件已移除");

    task.status = "downloading".into();
    assert_eq!(row_note(&task), "");
    assert_eq!(row(&task, false).note.as_str(), "");
}

#[test]
fn batch_partial_success_trims_created_urls_and_worker_keeps_accurate_item_numbers() {
    crate::offscreen::OffscreenPlatform::init_test();
    let workbench = Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (editor_tx, editor_rx) = mpsc::sync_channel(8);
    *workbench.editor_commands.borrow_mut() = editor_tx;

    workbench.open_editor("batch");
    let raw_urls = "https://cdn.example.test/one.zip\nhttps://cdn.example.test/two.zip\nhttps://cdn.example.test/three.zip";
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        editor.set_url(raw_urls.into());
    }
    workbench.editor_action("create");
    let WorkbenchJob::Batch(request_id, cmds) = editor_rx.try_recv().unwrap() else {
        panic!("expected batch job")
    };
    assert_eq!(cmds.len(), 3);

    let mut now = std::time::Instant::now();
    let mut replies = [
        Ok(CorePipeResponse::Events {
            request_id,
            events: vec![EventEnvelope {
                sequence: 1,
                event: CoreEvent::TaskCreated {
                    snapshot: TaskSnapshot {
                        task_id: "created-1".into(),
                        status: "queued".into(),
                        ..Default::default()
                    },
                },
            }],
        }),
        Ok(CorePipeResponse::Events {
            request_id,
            events: vec![EventEnvelope {
                sequence: 2,
                event: CoreEvent::DuplicateOffered {
                    task_id: "existing-2".into(),
                    action: "open".into(),
                    output_missing: false,
                    message: "任务已存在".into(),
                },
            }],
        }),
        Ok(CorePipeResponse::Error {
            request_id: Some(request_id),
            code: "core_command_failed".into(),
            message: "地址无效".into(),
        }),
    ]
    .into_iter();
    let response = execute_workbench_job(
        &mut Some(()),
        &mut now,
        std::time::Instant::now(),
        WorkbenchJob::Batch(request_id, cmds),
        || unreachable!(),
        |_, _| replies.next().unwrap(),
        |_| unreachable!(),
    );
    workbench.response(response);
    {
        let editor = workbench.editor.borrow();
        let editor = editor.as_ref().unwrap();
        assert!(editor.window().is_visible());
        assert_eq!(
            editor.get_url().as_str(),
            "https://cdn.example.test/two.zip\nhttps://cdn.example.test/three.zip",
            "confirmed created URL must be removed so retrying will not duplicate it"
        );
        assert!(editor.get_result().contains("第 2 项：任务已存在"));
        assert!(editor.get_result().contains("第 3 项：地址无效"));
        editor.hide().unwrap();
    }

    // Single-item CorePipeResponse::Error must NOT get a "第 1 项：" prefix,
    // and a prepended RejectHandoff must NOT shift a single ImportCurl error to "第 2 项：".
    let single_response = execute_workbench_job(
        &mut Some(()),
        &mut now,
        std::time::Instant::now(),
        WorkbenchJob::Batch(
            77,
            vec![
                CoreCommand::RejectHandoff {
                    handoff_id: "expired-handoff".into(),
                    suppress_site_kind: false,
                },
                CoreCommand::ImportCurl {
                    command: "curl invalid".into(),
                    options: TaskSpec::default(),
                },
            ],
        ),
        || unreachable!(),
        |_, req| match req {
            CorePipeRequest::Command {
                command: CoreCommand::RejectHandoff { .. },
                ..
            } => Ok(CorePipeResponse::Error {
                request_id: Some(77),
                code: "handoff_expired".into(),
                message: "交接已过期".into(),
            }),
            _ => Ok(CorePipeResponse::Error {
                request_id: Some(77),
                code: "curl_invalid".into(),
                message: "无法解析 cURL".into(),
            }),
        },
        |_| unreachable!(),
    );
    let CorePipeResponse::Events { events, .. } = single_response else {
        panic!("expected events response")
    };
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0].event,
        CoreEvent::Error { message, .. } if message == "无法解析 cURL"
    ));
    workbench.window.hide().unwrap();
}
