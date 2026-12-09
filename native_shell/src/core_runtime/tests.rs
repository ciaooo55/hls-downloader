#[test]
fn bulk_queue_assignment_returns_all_changes_after_history_rolls_over() {
    let ids: Vec<_> = (0..4097).map(|i| format!("task-{i}")).collect();
    let snapshots = ids.iter().map(|id| TaskSnapshot {
        task_id: id.clone(),
        ..Default::default()
    });
    let mut runtime = CoreRuntime::from_state(snapshots, [], 0);
    let updates = runtime.handle(CoreCommand::AssignQueue {
        task_ids: ids,
        queue_id: "batch".into(),
    });
    assert_eq!(updates.len(), 4097);
    assert_eq!(updates[0].sequence, 1);
    assert_eq!(updates.last().unwrap().sequence, 4097);
    assert!(runtime.event_batch_after(0).unwrap().resync_required);
}

#[test]
fn oversized_first_event_requests_resync() {
    let mut runtime = CoreRuntime::new();
    runtime.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Info,
        message: "x".repeat(hls_protocol::V7_PAGE_PAYLOAD_BUDGET),
    });
    let batch = runtime.event_batch_after(0).unwrap();
    assert!(batch.resync_required);
    assert!(batch.events.is_empty());
    assert_eq!(batch.latest_sequence, 1);
}

#[test]
fn unnamed_tasks_have_provisional_names_without_pinning_the_output_filename() {
    for (url, expected) in [
        ("https://example.test/slow.bin?token=secret", "slow.bin"),
        ("", "download"),
    ] {
        let mut runtime = super::CoreRuntime::new();
        let snapshot = runtime.create_task(crate::TaskSpec {
            url: url.into(),
            ..Default::default()
        });
        assert_eq!(snapshot.title, expected);
        assert!(snapshot.filename.is_empty());
        assert!(runtime
            .task_spec(&snapshot.task_id)
            .unwrap()
            .filename
            .is_empty());
        runtime.set_task_filename(&snapshot.task_id, "resolved.bin".into());
        let renamed = runtime.snapshot(&snapshot.task_id).unwrap();
        assert_eq!(renamed.filename, "resolved.bin");
        assert_eq!(renamed.title, "resolved.bin");
        assert!(renamed.output_path.is_empty());
        runtime.set_task_filename(&snapshot.task_id, String::new());
        assert_eq!(
            runtime.snapshot(&snapshot.task_id).unwrap().title,
            "resolved.bin"
        );
        runtime.set_output_path(&snapshot.task_id, "final.bin".into());
        assert_eq!(
            runtime.snapshot(&snapshot.task_id).unwrap().title,
            "final.bin"
        );
    }
    let mut runtime = super::CoreRuntime::new();
    let snapshot = runtime.create_task(crate::TaskSpec {
        url: "https://example.test/slow.bin".into(),
        filename: "chosen.bin".into(),
        title: "Custom title".into(),
        ..Default::default()
    });
    assert_eq!(snapshot.filename, "chosen.bin");
    runtime.set_task_filename(&snapshot.task_id, "resolved.bin".into());
    assert_eq!(
        runtime.snapshot(&snapshot.task_id).unwrap().title,
        "Custom title"
    );
}

#[test]
fn browser_connection_expires_and_is_not_restored_from_persisted_sequence() {
    let mut runtime = super::CoreRuntime::new();
    assert!(!runtime.browser_connected());
    runtime.handle(crate::CoreCommand::BrowserHello {
        version: "7.0.3".into(),
        browser: "Firefox".into(),
    });
    assert!(runtime.browser_connected());
    let restored = super::CoreRuntime::from_state([], [], runtime.latest_sequence());
    assert!(!restored.browser_connected());
    runtime.last_browser_hello =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(151));
    assert!(!runtime.browser_connected());
}

#[test]
fn get_task_is_a_pure_query() {
    // 单任务查询只回给请求方：不进事件环、不推进序号、不广播给其他订阅者。
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    let sequence = runtime.latest_sequence();
    assert!(runtime
        .handle(CoreCommand::GetTask {
            task_id: "task-1".into(),
        })
        .is_empty());
    assert_eq!(runtime.latest_sequence(), sequence);

    let mut core = crate::PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::CreateTask { spec: task() })
        .unwrap();
    let sequence = core.latest_sequence();
    let events = core
        .handle(CoreCommand::GetTask {
            task_id: "task-1".into(),
        })
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.event, CoreEvent::TaskUpdated { .. })),
        "GetTask 对已存在的任务应回 TaskUpdated，实际 {:?}",
        events.iter().map(|e| &e.event).collect::<Vec<_>>()
    );
    let missing = core
        .handle(CoreCommand::GetTask {
            task_id: "no-such-task".into(),
        })
        .unwrap();
    assert!(
        missing.iter().any(|e| matches!(&e.event,
        CoreEvent::Error { code, .. } if code == "task_not_found")),
        "GetTask 对不存在的任务应回 task_not_found"
    );
    assert_eq!(core.latest_sequence(), sequence);
}

#[test]
fn local_processing_keeps_queue_slots_and_pause_actions() {
    for status in ["processing", "remuxing", "finalizing"] {
        let mut runtime = CoreRuntime::from_state(
            [TaskSnapshot {
                task_id: "task-1".into(),
                status: status.into(),
                queue_id: "default".into(),
                ..Default::default()
            }],
            [("task-1".into(), task())],
            1,
        );
        assert_eq!(runtime.scheduler_task_flags(), (true, false), "{status}");
        assert_eq!(runtime.transfer_summary().0, 1, "{status}");
        assert!(runtime.queue_has_live_work("default"), "{status}");
        assert!(
            runtime
                .snapshot("task-1")
                .unwrap()
                .available_actions
                .iter()
                .any(|action| action == "pause"),
            "{status}"
        );
        runtime.handle(CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "pause".into(),
        });
        assert_eq!(
            runtime.snapshot("task-1").unwrap().status,
            "paused",
            "{status}"
        );
    }
}

use super::*;

#[test]
fn task_pages_bound_encoded_bytes_and_keep_deleted_cursor_valid() {
    let snapshots = (0..140).map(|index| TaskSnapshot {
        task_id: format!("task-{index:04}"),
        title: "媒".repeat(12_000),
        ..Default::default()
    });
    let mut runtime = CoreRuntime::from_state(snapshots, [], 10);
    let first = runtime.task_page(None, 128).unwrap();
    assert!(!first.tasks.is_empty());
    assert!(
        first.tasks.len() < 128,
        "byte limit must apply before the row limit"
    );
    let cursor = first.next.clone().unwrap();
    let frame = hls_protocol::encode_message(&hls_protocol::CorePipeResponse::TaskPage {
        request_id: 1,
        page: first.clone(),
    })
    .unwrap();
    assert!(frame.len() <= hls_protocol::V7_PIPE_MAX_FRAME + 4);
    runtime.tasks.remove(&cursor);
    let rest = runtime.task_page(Some(&cursor), 512).unwrap();
    assert!(rest.tasks.iter().all(|task| task.task_id > cursor));
    assert_eq!(first.tasks.len() + rest.tasks.len(), 140);
    runtime.tasks.clear();
    runtime.tasks.insert(
        "task-large".into(),
        Arc::new(TaskSnapshot {
            task_id: "task-large".into(),
            title: "x".repeat(hls_protocol::V7_PIPE_MAX_FRAME),
            ..Default::default()
        }),
    );
    assert!(runtime.task_page(None, 128).is_err());
}

#[test]
fn event_batch_reports_ring_loss_and_restarted_history() {
    let mut runtime = CoreRuntime::new();
    for _ in 0..4100 {
        runtime.emit(CoreEvent::Ready {
            protocol: "test".into(),
            version: 1,
        });
    }
    let stale = runtime.event_batch_after(0).unwrap();
    assert!(stale.resync_required);
    assert!(stale.events.is_empty());
    let oldest = runtime.events.front().unwrap().sequence;
    let available = runtime.event_batch_after(oldest - 1).unwrap();
    assert!(!available.resync_required);
    assert_eq!(available.events[0].sequence, oldest);
    let restored = CoreRuntime::from_state([], [], runtime.latest_sequence());
    assert!(restored.event_batch_after(oldest).unwrap().resync_required);
    assert!(
        !restored
            .event_batch_after(restored.latest_sequence())
            .unwrap()
            .resync_required
    );
    assert!(
        restored
            .event_batch_after(restored.latest_sequence() + 1)
            .unwrap()
            .resync_required
    );
}

#[test]
fn create_paused_does_not_enter_the_schedulable_queue() {
    let mut runtime = CoreRuntime::new();
    let mut spec = task();
    spec.start_paused = true;
    let events = runtime.handle(CoreCommand::CreateTask { spec });
    assert!(events.iter().any(
        |e| matches!(&e.event,CoreEvent::TaskCreated {snapshot} if snapshot.status=="paused")
    ));
    assert!(runtime.list_tasks().iter().all(|t| t.status != "queued"));
}

fn task() -> TaskSpec {
    TaskSpec {
        url: "https://example.test/file.bin".into(),
        resource_kind: ResourceKind::File,
        title: "Demo".into(),
        filename: "demo.bin".into(),
        download_dir: "".into(),
        request_method: "GET".into(),
        credential_ref: None,
        replay_context_ref: None,
        concurrency: 8,
        checksum: None,
        expected_size: None,
        etag: String::new(),
        last_modified: String::new(),
        ..Default::default()
    }
}

#[test]
fn rollback_checkpoint_isolated_from_task_changes_and_event_ring_rollover() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    for index in 0..4096 {
        runtime.emit(CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: index.to_string(),
        });
    }
    let checkpoint = runtime.clone();
    let old_tasks = checkpoint.list_tasks();
    let old_spec = checkpoint.task_spec("task-1").unwrap().clone();
    let old_events = checkpoint.events_after(0, 4096);

    runtime.assign_queue(&["task-1".into()], "night");
    let mut spec = runtime.task_spec("task-1").unwrap().clone();
    spec.url = "https://example.test/new.bin".into();
    runtime.replace_spec("task-1", spec);
    runtime.set_output_path("task-1", "updated.bin".into());

    assert_eq!(checkpoint.list_tasks(), old_tasks);
    assert_eq!(checkpoint.task_spec("task-1"), Some(&old_spec));
    assert_eq!(checkpoint.events_after(0, 4096), old_events);
    assert_eq!(runtime.task_spec("task-1").unwrap().queue_id, "night");
    assert_eq!(
        runtime.snapshot("task-1").unwrap().output_path,
        "updated.bin"
    );
    let delta = runtime.events_after(checkpoint.latest_sequence(), 2);
    assert_eq!(delta.len(), 2);
    assert_eq!(delta[0].sequence, checkpoint.latest_sequence() + 1);
    assert_eq!(delta[1].sequence, checkpoint.latest_sequence() + 2);
    assert!(runtime
        .events_after(runtime.latest_sequence(), 256)
        .is_empty());
}

#[test]
fn task_lifecycle_is_shared_with_ui() {
    let mut runtime = CoreRuntime::new();
    let created = runtime.handle(CoreCommand::CreateTask { spec: task() });
    let task_id = match &created[0].event {
        CoreEvent::TaskCreated { snapshot } => snapshot.task_id.clone(),
        other => panic!("unexpected event: {other:?}"),
    };
    runtime.handle(CoreCommand::TaskAction {
        task_id: task_id.clone(),
        action: "start".into(),
    });
    assert_eq!(runtime.snapshot(&task_id).unwrap().status, "downloading");
    runtime.handle(CoreCommand::TaskAction {
        task_id: task_id.clone(),
        action: "pause".into(),
    });
    assert_eq!(runtime.snapshot(&task_id).unwrap().status, "paused");
}

#[test]
fn progress_uses_work_directory_and_keeps_worker_count_separate_from_painted_parts() {
    let root = std::env::temp_dir().join(format!("hls-v7-runtime-progress-{}", std::process::id()));
    let spec = TaskSpec {
        download_dir: root.join("downloads").to_string_lossy().into_owned(),
        work_dir: root.join("staging").to_string_lossy().into_owned(),
        ..task()
    };
    let paths = crate::TaskPaths::for_task("task-1", &spec).unwrap();
    paths.prepare().unwrap();
    std::fs::write(
        paths.progress.with_file_name("native-engine.ranges.json"),
        r#"{"ranges":[[0,3]]}"#,
    )
    .unwrap();
    std::fs::write(
        paths.progress.with_file_name("native-engine.active.json"),
        r#"{"ranges":[[4,6],[6,8]]}"#,
    )
    .unwrap();
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec });
    runtime.handle(CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 4,
        total_bytes: Some(16),
        speed_bytes_per_sec: 1,
        stage: "transfer".into(),
        status: "downloading".into(),
    });
    let snapshot = runtime.snapshot("task-1").unwrap();
    assert_eq!(snapshot.active_workers, 2);
    assert_eq!(snapshot.completed_ranges, 1);
    assert_eq!(snapshot.total_ranges, 3);
    assert_eq!(snapshot.connection_parts[1].state, "active");
    assert_eq!(snapshot.connection_parts[1].start, 4);
    assert_eq!(snapshot.connection_parts[1].end, 7);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn legal_actions_follow_state_and_completed_output_type() {
    let mut active = TaskSnapshot {
        status: "recording".into(),
        ..TaskSnapshot::default()
    };
    assert_eq!(legal_actions(&active), vec!["pause", "cancel", "delete"]);

    active.status = "queued".into();
    let queued = legal_actions(&active);
    assert!(queued.iter().any(|action| action == "pause"));
    assert!(queued.iter().any(|action| action == "cancel"));

    active.status = "completed".into();
    active.filename = "movie.mp4".into();
    let media = legal_actions(&active);
    assert!(media.iter().any(|action| action == "open_folder"));
    assert!(media.iter().any(|action| action == "play"));
    assert!(!media.iter().any(|action| action == "launch"));

    active.filename = "setup.exe".into();
    let executable = legal_actions(&active);
    assert!(executable.iter().any(|action| action == "launch"));
    assert!(!executable.iter().any(|action| action == "play"));

    active.output_missing = true;
    assert_eq!(legal_actions(&active), vec!["retry", "delete"]);
}

#[test]
fn structured_failure_survives_snapshot_and_retry_clears_it() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.report_failure(
        "task-1",
        TaskFailure {
            code: "HTTP_404".into(),
            message: "HTTP 404".into(),
            stage: "transfer".into(),
            url: "https://example.test/missing.bin?token=secret".into(),
            hint: "重新识别资源".into(),
            http_status: Some(404),
            attempt: 2,
        },
    );
    let failed = runtime.snapshot("task-1").unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.stage, "transfer");
    assert_eq!(failed.error_code.as_deref(), Some("HTTP_404"));
    assert_eq!(failed.error_message.as_deref(), Some("HTTP 404"));
    assert_eq!(failed.http_status, Some(404));
    assert_eq!(failed.error_attempt, 2);

    runtime.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "retry".into(),
    });
    let retrying = runtime.snapshot("task-1").unwrap();
    assert_eq!(retrying.status, "downloading");
    assert!(retrying.error_code.is_none());
    assert!(retrying.error_message.is_none());
    assert!(retrying.error_stage.is_empty());
    assert!(retrying.error_url.is_empty());
    assert!(retrying.error_hint.is_empty());
    assert!(retrying.http_status.is_none());
    assert_eq!(retrying.error_attempt, 0);
}

#[test]
fn late_recording_progress_cannot_reopen_a_finished_recording() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    let progress = |stage: &str, status: &str| CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 32,
        total_bytes: None,
        speed_bytes_per_sec: 3,
        stage: stage.into(),
        status: status.into(),
    };
    runtime.handle(progress("transfer", "recording"));
    let active = runtime.snapshot("task-1").unwrap();
    assert!(active.available_actions.iter().any(|a| a == "finish"));
    if active.resource_kind == ResourceKind::File {
        assert!(!active.available_actions.iter().any(|a| a == "pause"));
    }
    runtime.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "finish".into(),
    });
    runtime.handle(progress("transfer", "recording"));
    let saving = runtime.snapshot("task-1").unwrap();
    assert_eq!(saving.status, "merging");
    assert!(!saving
        .available_actions
        .iter()
        .any(|action| action == "finish"));
    runtime.handle(progress("merging", "merging"));
    runtime.handle(progress("finished", "completed"));
    assert_eq!(runtime.snapshot("task-1").unwrap().status, "completed");
}

#[test]
fn late_active_progress_cannot_overwrite_a_paused_task() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "start".into(),
    });
    runtime.handle(CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 100,
        total_bytes: Some(1_000),
        speed_bytes_per_sec: 50,
        stage: "transfer".into(),
        status: "downloading".into(),
    });
    runtime.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "pause".into(),
    });

    runtime.handle(CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 120,
        total_bytes: Some(1_000),
        speed_bytes_per_sec: 50,
        stage: "transfer".into(),
        status: "downloading".into(),
    });

    let paused = runtime.snapshot("task-1").unwrap();
    assert_eq!(paused.status, "paused");
    assert_eq!(paused.stage, "waiting");
    assert_eq!(paused.downloaded_bytes, 120);
    assert_eq!(paused.speed_bytes_per_sec, 0);
    assert!(paused
        .available_actions
        .iter()
        .any(|action| action == "resume"));
    assert!(!paused
        .available_actions
        .iter()
        .any(|action| action == "pause"));

    runtime.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "resume".into(),
    });
    runtime.handle(CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 140,
        total_bytes: Some(1_000),
        speed_bytes_per_sec: 50,
        stage: "transfer".into(),
        status: "downloading".into(),
    });
    assert_eq!(runtime.snapshot("task-1").unwrap().status, "downloading");
}

#[test]
fn media_push_resolution_accepts_only_one_terminal_result() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::RequestMediaPush {
        request: MediaPushRequest {
            id: "push-1".into(),
            push_kind: "cast".into(),
            url: "https://example.test/media.mp4".into(),
            title: "Demo".into(),
            status: "pending".into(),
            message: String::new(),
            location: String::new(),
            credential_ref: None,
            mime_type: String::new(),
            created_at_ms: 1,
        },
    });

    let invalid = runtime.handle(CoreCommand::ResolveMediaPush {
        request_id: "push-1".into(),
        status: "pending".into(),
        message: "not terminal".into(),
        location: String::new(),
    });
    assert!(invalid.iter().any(|event| matches!(
        &event.event,
        CoreEvent::Error { code, .. } if code == "media_push_status_invalid"
    )));
    assert_eq!(
        runtime.media_push_requests.get("push-1").unwrap().status,
        "pending"
    );

    let failed = runtime.handle(CoreCommand::ResolveMediaPush {
        request_id: "push-1".into(),
        status: "failed".into(),
        message: "receiver failed".into(),
        location: String::new(),
    });
    assert!(failed.iter().any(|event| matches!(
        &event.event,
        CoreEvent::MediaPushResolved { request }
            if request.id == "push-1" && request.status == "failed"
    )));
    assert!(!runtime.media_push_requests.contains_key("push-1"));

    let late_success = runtime.handle(CoreCommand::ResolveMediaPush {
        request_id: "push-1".into(),
        status: "done".into(),
        message: "late success".into(),
        location: "http://127.0.0.1:9978".into(),
    });
    assert!(late_success.iter().any(|event| matches!(
        &event.event,
        CoreEvent::Error { code, .. } if code == "media_push_not_found"
    )));
    assert!(!late_success
        .iter()
        .any(|event| matches!(event.event, CoreEvent::MediaPushResolved { .. })));
}

#[test]
fn reorder_swaps_adjacent_queue_index() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    let tasks = runtime.list_tasks();
    assert_eq!(tasks[0].task_id, "task-1");
    runtime.handle(CoreCommand::ReorderQueue {
        task_id: "task-1".into(),
        delta: 1,
    });
    let tasks = runtime.list_tasks();
    assert_eq!(tasks[0].task_id, "task-2");
    assert_eq!(tasks[1].task_id, "task-1");
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::ReorderQueue {
        task_id: "task-2".into(),
        delta: 2,
    });
    let tasks = runtime.list_tasks();
    assert_eq!(
        tasks
            .iter()
            .map(|item| item.task_id.as_str())
            .collect::<Vec<_>>(),
        vec!["task-1", "task-3", "task-2"]
    );
    for (delta, expected) in [(i32::MAX, "task-1"), (i32::MIN, "task-3")] {
        runtime.handle(CoreCommand::ReorderQueue {
            task_id: "task-3".into(),
            delta,
        });
        assert_eq!(runtime.list_tasks()[0].task_id, expected);
    }
}

#[test]
fn place_queue_moves_to_top_and_bottom() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::PlaceQueue {
        task_id: "task-1".into(),
        before_id: "^".into(),
    });
    let tasks = runtime.list_tasks();
    assert_eq!(tasks[0].task_id, "task-1");
    runtime.handle(CoreCommand::PlaceQueue {
        task_id: "task-1".into(),
        before_id: String::new(),
    });
    let tasks = runtime.list_tasks();
    assert_eq!(tasks.last().unwrap().task_id, "task-1");
}

#[test]
fn assign_queue_updates_snapshot_and_spec_then_reorders_inside_destination() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    runtime.handle(CoreCommand::CreateTask { spec: task() });

    let events = runtime.handle(CoreCommand::AssignQueue {
        task_ids: vec!["task-1".into(), "task-3".into()],
        queue_id: "night-media".into(),
    });
    assert_eq!(runtime.snapshot("task-1").unwrap().queue_id, "night-media");
    assert_eq!(runtime.task_spec("task-3").unwrap().queue_id, "night-media");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.event, CoreEvent::TaskUpdated { .. }))
            .count(),
        2
    );

    runtime.handle(CoreCommand::ReorderQueue {
        task_id: "task-3".into(),
        delta: -1,
    });
    assert!(
        runtime.snapshot("task-3").unwrap().queue_index
            < runtime.snapshot("task-1").unwrap().queue_index
    );
    assert_eq!(
        runtime.snapshot("task-2").unwrap().queue_id,
        crate::DEFAULT_QUEUE_ID
    );
}

#[test]
fn blank_queue_assignment_is_rejected_without_mutating_tasks() {
    let mut runtime = CoreRuntime::new();
    runtime.handle(CoreCommand::CreateTask { spec: task() });
    let events = runtime.handle(CoreCommand::AssignQueue {
        task_ids: vec!["task-1".into()],
        queue_id: "  ".into(),
    });
    assert_eq!(
        runtime.snapshot("task-1").unwrap().queue_id,
        crate::DEFAULT_QUEUE_ID
    );
    assert!(events.iter().any(|event| matches!(
        &event.event,
        CoreEvent::Error { code, .. } if code == "queue_id_missing"
    )));
}

#[test]
fn accept_handoff_creates_task_and_reject_drops_offer() {
    let mut runtime = CoreRuntime::new();
    let events = runtime.handle(CoreCommand::OfferResource {
        offer: ResourceOffer {
            url: "https://cdn.test/setup.exe".into(),
            resource_kind: ResourceKind::File,
            local_source_path: None,
            owner: "tab:1".into(),
            evidence: vec!["download_item".into()],
            confidence: 0.9,
            source_page_url: "https://site.test/".into(),
            credential_ref: None,
            replay_context_ref: None,
            request_method: "GET".into(),
            handoff_id: "handoff-ui".into(),
            filename: "setup.exe".into(),
            title: "Setup".into(),
            mime_type: "application/vnd.microsoft.portable-executable".into(),
            size: 1024,
            preferred_bandwidth: 2_500_000,
            preferred_height: 720,
            preferred_variant_id: "v2".into(),
            audio_url: String::new(),
            resource_key: String::new(),
        },
    });
    assert!(matches!(events[0].event, CoreEvent::HandoffOffered { .. }));
    let accepted = runtime.handle(CoreCommand::AcceptHandoff {
        handoff_id: "handoff-ui".into(),
        filename: "installer.exe".into(),
        download_dir: String::new(),
        allow_duplicate: false,
        trusted_ui: false,
        start_paused: false,
        queue_id: String::new(),
        spec_override: None,
    });
    assert!(matches!(accepted[0].event, CoreEvent::TaskCreated { .. }));
    match &accepted[1].event {
        CoreEvent::HandoffResolved {
            handoff_id,
            task_id,
        } => {
            assert_eq!(handoff_id, "handoff-ui");
            assert_eq!(task_id.as_deref(), Some("task-1"));
        }
        other => panic!("expected HandoffResolved, got {other:?}"),
    }
    assert_eq!(runtime.list_tasks()[0].filename, "installer.exe");
    assert_eq!(
        runtime.task_spec("task-1").unwrap().preferred_bandwidth,
        2_500_000
    );
    assert_eq!(runtime.task_spec("task-1").unwrap().preferred_height, 720);
    assert_eq!(
        runtime.task_spec("task-1").unwrap().preferred_variant_id,
        "v2"
    );
    assert_eq!(
        runtime.task_spec("task-1").unwrap().mime_type,
        "application/vnd.microsoft.portable-executable"
    );
    runtime.handle(CoreCommand::OfferResource {
        offer: ResourceOffer {
            url: "https://cdn.test/other.bin".into(),
            handoff_id: "handoff-reject".into(),
            filename: "other.bin".into(),
            ..Default::default()
        },
    });
    let rejected = runtime.handle(CoreCommand::RejectHandoff {
        handoff_id: "handoff-reject".into(),
        suppress_site_kind: false,
    });
    match &rejected[0].event {
        CoreEvent::HandoffResolved {
            handoff_id,
            task_id,
        } => {
            assert_eq!(handoff_id, "handoff-reject");
            assert!(task_id.is_none());
        }
        other => panic!("expected HandoffResolved, got {other:?}"),
    }
    assert!(runtime.pending_handoff("handoff-ui").is_none());
    assert!(runtime.pending_handoff("handoff-reject").is_none());
}

#[test]
fn event_cursor_is_monotonic_and_bounded() {
    let mut runtime = CoreRuntime::new();
    for _ in 0..5000 {
        runtime.handle(CoreCommand::Ping);
    }
    assert!(runtime.events_after(0, 10).len() <= 10);
    assert!(runtime.latest_sequence() >= 5000);
    assert!(runtime.events.len() <= 4096);
}

#[test]
fn merge_handoff_spec_override_clears_stale_variant_id_on_same_url_quality_change() {
    let offer_url = "https://cdn.example.test/live/master.m3u8";
    let mut base = TaskSpec {
        url: offer_url.into(),
        resource_kind: ResourceKind::Hls,
        preferred_bandwidth: 5_000_000,
        preferred_height: 1080,
        preferred_variant_id: "1080p/index.m3u8".into(),
        ..Default::default()
    };
    // Unprobed editor submission (bandwidth=0, height=0, variant_id="") keeps original offer variant.
    merge_handoff_spec_override(
        &mut base,
        offer_url,
        TaskSpec {
            url: offer_url.into(),
            resource_kind: ResourceKind::Hls,
            ..Default::default()
        },
    );
    assert_eq!(base.preferred_variant_id, "1080p/index.m3u8");
    assert_eq!(base.preferred_height, 1080);

    // Probed HLS variant selection on same URL emits empty `preferred_variant_id` with new height/bandwidth;
    // stale `preferred_variant_id` must be cleared so `hls::select_variant_for` honors 480p.
    merge_handoff_spec_override(
        &mut base,
        offer_url,
        TaskSpec {
            url: offer_url.into(),
            resource_kind: ResourceKind::Hls,
            preferred_bandwidth: 1_200_000,
            preferred_height: 480,
            preferred_variant_id: String::new(),
            ..Default::default()
        },
    );
    assert!(base.preferred_variant_id.is_empty());
    assert_eq!(base.preferred_height, 480);
    assert_eq!(base.preferred_bandwidth, 1_200_000);
}

#[test]
fn inactive_transitions_clear_stale_speed_eta_workers_active_parts() {
    let seed_snapshot = TaskSnapshot {
        task_id: "task-1".into(),
        title: "archive.bin".into(),
        filename: "archive.bin".into(),
        url: "https://cdn.example.test/archive.bin".into(),
        resource_kind: ResourceKind::File,
        status: "downloading".into(),
        stage: "transfer".into(),
        downloaded_bytes: 256,
        total_bytes: Some(1024),
        speed_bytes_per_sec: 128,
        eta_seconds: Some(6),
        active_workers: 2,
        completed_ranges: 1,
        total_ranges: 2,
        connection_hint: "0B-256B 已完成 · 256B-512B 传输中".into(),
        connection_parts: vec![
            hls_protocol::ConnectionPart {
                start: 0,
                end: 255,
                done: 256,
                state: "done".into(),
            },
            hls_protocol::ConnectionPart {
                start: 256,
                end: 1023,
                done: 0,
                state: "active".into(),
            },
        ],
        ..Default::default()
    };
    let seed_spec = TaskSpec {
        url: "https://cdn.example.test/archive.bin".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let mut runtime = CoreRuntime::from_state([seed_snapshot], [("task-1".into(), seed_spec)], 1);
    let task_id = "task-1";
    let active = runtime.snapshot(task_id).unwrap();
    assert_eq!(active.speed_bytes_per_sec, 128);
    assert_eq!(active.eta_seconds, Some(6));
    assert!(active.active_workers > 0);
    assert!(active.connection_parts.iter().any(|p| p.state == "active"));
    assert!(active.connection_hint.contains("传输中"));

    runtime.handle(CoreCommand::TaskAction {
        task_id: task_id.into(),
        action: "pause".into(),
    });
    let paused = runtime.snapshot(task_id).unwrap();
    assert_eq!(paused.status, "paused");
    assert_eq!(paused.speed_bytes_per_sec, 0);
    assert_eq!(paused.eta_seconds, None);
    assert_eq!(paused.active_workers, 0);
    assert!(paused.connection_parts.iter().all(|p| p.state != "active"));
    assert!(!paused.connection_hint.contains("传输中"));

    // Resume then fail: report_failure must also clear ETA, workers, active parts.
    runtime.handle(CoreCommand::TaskAction {
        task_id: task_id.into(),
        action: "resume".into(),
    });
    let resumed_ev =
        runtime.progress_event(task_id, 512, Some(1024), 64, "transfer", "downloading");
    runtime.commit_progress(resumed_ev);
    runtime.report_failure(
        task_id,
        TaskFailure {
            code: "network_error".into(),
            message: "connection reset".into(),
            stage: "transfer".into(),
            url: "https://cdn.example.test/archive.bin".into(),
            hint: String::new(),
            http_status: None,
            attempt: 1,
        },
    );
    let failed = runtime.snapshot(task_id).unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.speed_bytes_per_sec, 0);
    assert_eq!(failed.eta_seconds, None);
    assert_eq!(failed.active_workers, 0);
    assert!(failed.connection_parts.iter().all(|p| p.state != "active"));
    assert!(!failed.connection_hint.contains("传输中"));
}
