use super::*;
use crate::{CoreCommand, ResourceKind, TaskSpec};

fn browser_admission(id: &str, request_id: &str) -> String {
    serde_json::json!({
        "id": id, "request_id": request_id,
        "offer": crate::ResourceOffer {
            handoff_id: id.into(), url: "https://cdn.test/setup.exe".into(),
            filename: "setup.exe".into(), ..Default::default()
        },
        "filename": "setup.exe", "title": "", "mime_type": "", "size": 0,
        "status": "pending", "presentation": "queued", "task_id": null,
        "created_at_ms": 1
    })
    .to_string()
}

#[test]
fn rejected_commands_and_failed_commits_preserve_the_account_password() {
    let mut core = PersistentCore::in_memory().unwrap();
    let accepted = "sftp://alice:accepted@host/file";
    let rejected = "sftp://alice:rejected@host/file";
    let clean = core.store().sanitize_urls(accepted.to_owned()).unwrap();
    let events = core
        .handle(CoreCommand::GetTask {
            task_id: rejected.into(),
        })
        .unwrap();
    assert!(
        matches!(&events[0].event, crate::CoreEvent::Error { message, .. } if message.contains(&clean) && !message.contains("rejected"))
    );
    let spec = TaskSpec {
        url: rejected.into(),
        resource_kind: ResourceKind::Sftp,
        filename: "file".into(),
        ..Default::default()
    };
    assert!(core.replace_spec("missing", spec.clone()).is_err());
    assert_eq!(core.store().hydrate_url(&clean).unwrap(), accepted);
    core.store().connection.execute_batch(
        "CREATE TRIGGER reject_spec BEFORE INSERT ON task_specs BEGIN SELECT RAISE(ABORT, 'reject'); END;"
    ).unwrap();
    assert!(core.handle(CoreCommand::CreateTask { spec }).is_err());
    assert!(core.tasks().is_empty());
    assert_eq!(core.store().hydrate_url(&clean).unwrap(), accepted);
}

#[test]
fn task_creation_and_explicit_proxy_commit_together() {
    let mut core = PersistentCore::in_memory().unwrap();
    let proxy = "http://alice:proxy-secret@proxy.example:8080";
    let spec = TaskSpec {
        url: "https://cdn.test/atomic.bin".into(),
        filename: "atomic.bin".into(),
        start_paused: true,
        ..Default::default()
    };
    let sequence = core.latest_sequence();
    core.store()
        .connection
        .execute_batch(
            "CREATE TRIGGER reject_explicit_proxy BEFORE UPDATE OF explicit_proxy ON task_specs \
         BEGIN SELECT RAISE(ABORT, 'injected proxy failure'); END;",
        )
        .unwrap();
    assert!(core
        .create_task_with_explicit_proxy(spec.clone(), proxy)
        .is_err());
    assert!(core.tasks().is_empty());
    assert!(core.store().load_tasks().unwrap().is_empty());
    assert!(core.store().load_task_specs().unwrap().is_empty());
    assert_eq!(core.latest_sequence(), sequence);
    assert_eq!(
        core.store()
            .hydrate_proxy("http://alice@proxy.example:8080")
            .unwrap(),
        "http://alice@proxy.example:8080"
    );

    core.store()
        .connection
        .execute_batch("DROP TRIGGER reject_explicit_proxy")
        .unwrap();
    core.create_task_with_explicit_proxy(spec, proxy).unwrap();
    assert_eq!(
        core.store()
            .task_explicit_proxy("task-1")
            .unwrap()
            .as_deref(),
        Some("http://alice@proxy.example:8080")
    );
    assert_eq!(
        core.store()
            .hydrate_proxy("http://alice@proxy.example:8080")
            .unwrap(),
        proxy
    );
}

#[test]
fn handoff_replay_cannot_replace_the_admitted_password() {
    let mut core = PersistentCore::in_memory().unwrap();
    let encoded = browser_admission("first", "same-request");
    let record = |password: &str| {
        encoded.replace(
            "https://cdn.test/setup.exe",
            &format!("ftp://user:{password}@host/setup.exe"),
        )
    };
    let first = core.admit_handoff(&record("first-secret")).unwrap();
    assert!(!first.contains("first-secret"));
    assert_eq!(core.admit_handoff(&record("second-secret")).unwrap(), first);
    assert_eq!(
        core.store()
            .hydrate_url("ftp://user@host/setup.exe")
            .unwrap(),
        "ftp://user:first-secret@host/setup.exe"
    );
}

#[test]
fn generated_handoff_after_restore_preserves_pending_and_resolved_requests() {
    let mut store = CoreStore::in_memory().unwrap();
    let pending = browser_admission("handoff-1", "original");
    let rejected = browser_admission("handoff-2", "old").replace("pending", "rejected");
    store
        .save_handoff("handoff-1", &pending, "pending", None, 1)
        .unwrap();
    store
        .save_handoff("handoff-2", &rejected, "rejected", None, 2)
        .unwrap();
    let mut core = PersistentCore::from_store(store).unwrap();
    let events = core
        .handle(CoreCommand::OfferResource {
            offer: crate::ResourceOffer {
                url: "https://cdn.test/other.zip".into(),
                ..Default::default()
            },
        })
        .unwrap();
    let crate::CoreEvent::HandoffOffered { offer } = &events[0].event else {
        panic!("missing offer");
    };
    core.handle(CoreCommand::RejectHandoff {
        handoff_id: offer.handoff_id.clone(),
        suppress_site_kind: false,
    })
    .unwrap();
    assert_eq!(
        core.pending_handoff("handoff-1").unwrap().url,
        "https://cdn.test/setup.exe"
    );
    assert_eq!(
        core.store()
            .query_handoffs(None, Some("old"), false)
            .unwrap(),
        vec![rejected]
    );
    assert_eq!(
        core.store().query_handoffs(None, None, true).unwrap(),
        vec![pending]
    );
    assert_eq!(core.store().load_handoffs().unwrap().len(), 3);
}

#[test]
fn handoff_admission_retries_return_one_offer_without_reopening_rejection() {
    let mut core = PersistentCore::in_memory().unwrap();
    let first = core
        .admit_handoff(&browser_admission("first", "same-request"))
        .unwrap();
    let sequence = core.latest_sequence();
    assert_eq!(
        core.admit_handoff(&browser_admission("second", "same-request"))
            .unwrap(),
        first
    );
    assert_eq!(core.latest_sequence(), sequence);
    assert_eq!(core.store().load_handoffs().unwrap().len(), 1);
    assert!(core
        .admit_handoff(&browser_admission("first", "different-request"))
        .is_err());
    assert_eq!(core.store().load_handoffs().unwrap(), vec![first]);
    core.handle(CoreCommand::RejectHandoff {
        handoff_id: "first".into(),
        suppress_site_kind: false,
    })
    .unwrap();
    let sequence = core.latest_sequence();
    let retry: serde_json::Value = serde_json::from_str(
        &core
            .admit_handoff(&browser_admission("third", "same-request"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(retry["id"], "first");
    assert_eq!(retry["status"], "rejected");
    assert_eq!(core.latest_sequence(), sequence);
}

#[test]
fn handoff_admission_write_failure_rolls_back_row_event_and_runtime() {
    let root = std::env::temp_dir().join(format!(
        "hls-admission-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = root.join("core.db");
    let mut core = PersistentCore::open(&path).unwrap();
    let sequence = core.latest_sequence();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_checkpoint BEFORE INSERT ON event_checkpoints BEGIN SELECT RAISE(ABORT, 'injected admission failure'); END;").unwrap();
    assert!(core
        .admit_handoff(&browser_admission("first", "same-request"))
        .is_err());
    assert!(core.store().load_handoffs().unwrap().is_empty());
    assert_eq!(core.latest_sequence(), sequence);
    assert_eq!(*core.event_notify.0.lock().unwrap(), sequence);
    connection
        .execute_batch("DROP TRIGGER reject_checkpoint")
        .unwrap();
    let rejected = core
        .handle(CoreCommand::RejectHandoff {
            handoff_id: "first".into(),
            suppress_site_kind: false,
        })
        .unwrap();
    assert!(rejected.iter().any(|event| matches!(&event.event, crate::CoreEvent::Error { code, .. } if code == "handoff_not_found")));
    core.admit_handoff(&browser_admission("second", "same-request"))
        .unwrap();
    core.handle(CoreCommand::RejectHandoff {
        handoff_id: "second".into(),
        suppress_site_kind: false,
    })
    .unwrap();
    assert_eq!(core.store().load_handoffs().unwrap().len(), 1);
    drop(connection);
    drop(core);
    // Pending admission restores from the same transaction after restart.
    let mut core = PersistentCore::open(&path).unwrap();
    core.admit_handoff(&browser_admission("pending", "restart-request"))
        .unwrap();
    drop(core);
    let mut core = PersistentCore::open(&path).unwrap();
    let recovered: serde_json::Value = serde_json::from_str(
        &core
            .admit_handoff(&browser_admission("duplicate", "restart-request"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(recovered["id"], "pending");
    core.handle(CoreCommand::RejectHandoff {
        handoff_id: "pending".into(),
        suppress_site_kind: false,
    })
    .unwrap();
    let row = core
        .store()
        .query_handoffs(Some("pending"), None, false)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row).unwrap()["status"],
        "rejected"
    );
    drop(core);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn handoff_admission_concurrent_hosts_share_one_committed_offer() {
    let coordinator = crate::CoreCoordinator::new(PersistentCore::in_memory().unwrap());
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let workers: Vec<_> = ["host-a", "host-b"]
        .into_iter()
        .map(|id| {
            let coordinator = coordinator.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let encoded = browser_admission(id, "same-request");
                barrier.wait();
                coordinator.admit_handoff(&encoded).unwrap()
            })
        })
        .collect();
    barrier.wait();
    let receipts: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(receipts[0], receipts[1]);
    let core = coordinator.lock().unwrap();
    assert_eq!(core.store().load_handoffs().unwrap().len(), 1);
    assert_eq!(
        core.events_after(0, 100)
            .iter()
            .filter(|event| matches!(event.event, crate::CoreEvent::HandoffOffered { .. }))
            .count(),
        1
    );
}

#[test]
fn failed_commit_restores_snapshot_spec_sequence_and_notification() {
    let root = std::env::temp_dir().join(format!(
        "hls-core-rollback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = root.join("core.db");
    let mut core = PersistentCore::open(&path).unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    // 填满历史环；失败的进度不能挤掉最早事件或推进订阅游标。
    for index in 0..4096 {
        core.runtime.emit(crate::CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: index.to_string(),
        });
    }
    core.emit(crate::CoreEvent::TaskExport {
        format: "json".into(),
        data: "{}".into(),
        task_count: 0,
    })
    .unwrap();
    let tasks = core.tasks();
    let spec = core.task_spec("task-1").unwrap().clone();
    let sequence = core.latest_sequence();
    let events = core.events_after(0, 4096);
    let progress = CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 1024,
        total_bytes: Some(4096),
        speed_bytes_per_sec: 512,
        stage: "transfer".into(),
        status: "downloading".into(),
    };
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_task_write BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();

    assert!(core.handle(progress.clone()).is_err());
    assert!(core
        .set_output_path("task-1", "changed.bin".into())
        .is_err());
    assert!(core
        .set_task_filename("task-1", "changed.bin".into())
        .is_err());
    let mut changed = spec.clone();
    changed.url = "https://example.test/changed.bin".into();
    assert!(core.replace_spec("task-1", changed).is_err());
    assert_eq!(core.tasks(), tasks);
    assert_eq!(core.store().load_tasks().unwrap(), tasks);
    assert_eq!(core.task_spec("task-1"), Some(&spec));
    assert_eq!(core.store().load_task_specs().unwrap()[0].1, spec);
    assert_eq!(core.latest_sequence(), sequence);
    assert_eq!(core.events_after(0, 4096), events);
    assert_eq!(*core.event_notify.0.lock().unwrap(), sequence);

    connection
        .execute_batch("DROP TRIGGER reject_task_write")
        .unwrap();
    // 在快照和日志已写入事务后再失败，二者仍必须与事件检查点一起回滚。
    connection.execute_batch("CREATE TRIGGER reject_checkpoint BEFORE INSERT ON event_checkpoints BEGIN SELECT RAISE(ABORT, 'injected checkpoint failure'); END;").unwrap();
    assert!(core.handle(progress.clone()).is_err());
    assert!(core
        .emit(crate::CoreEvent::Error {
            code: "inject".into(),
            message: "checkpoint blocked".into(),
        })
        .is_err());
    assert!(core
        .emit(crate::CoreEvent::MediaPushRequested {
            request: crate::MediaPushRequest {
                id: "must-not-persist".into(),
                push_kind: "tvbox".into(),
                url: "https://example.test/video.mp4".into(),
                title: "Video".into(),
                status: "pending".into(),
                message: String::new(),
                location: String::new(),
                credential_ref: None,
                mime_type: String::new(),
                created_at_ms: 1,
            },
        })
        .is_err());
    assert!(core.store().load_handoffs().unwrap().is_empty());
    assert_eq!(core.tasks(), tasks);
    assert_eq!(core.store().load_tasks().unwrap(), tasks);
    assert!(core
        .store()
        .load_task_log("task-1", 500)
        .unwrap()
        .is_empty());
    assert_eq!(core.store().latest_sequence().unwrap(), sequence);
    assert_eq!(core.latest_sequence(), sequence);
    assert_eq!(core.events_after(0, 4096), events);
    assert_eq!(*core.event_notify.0.lock().unwrap(), sequence);
    connection
        .execute_batch("DROP TRIGGER reject_checkpoint")
        .unwrap();
    let committed = core.handle(progress).unwrap();
    assert_eq!(committed[0].sequence, sequence + 1);
    assert_eq!(core.events_after(sequence, 1), committed);
    assert_eq!(core.snapshot("task-1").unwrap().downloaded_bytes, 1024);
    assert_eq!(core.store().load_tasks().unwrap(), core.tasks());
    core.set_output_path("task-1", "committed.bin".into())
        .unwrap();
    assert_eq!(*core.event_notify.0.lock().unwrap(), core.latest_sequence());
    assert_eq!(core.events_after(sequence, 1)[0].sequence, sequence + 1);
    drop(connection);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn persisted_progress_preserves_runtime_lifecycle_and_other_tasks() {
    let mut core = PersistentCore::in_memory().unwrap();
    let mut runtime = CoreRuntime::new();
    let progress = |task_id: &str, bytes, status: &str, stage: &str| CoreCommand::UpdateProgress {
        task_id: task_id.into(),
        downloaded_bytes: bytes,
        total_bytes: Some(4096),
        speed_bytes_per_sec: 512,
        stage: stage.into(),
        status: status.into(),
    };
    for command in [
        CoreCommand::CreateTask { spec: test_spec() },
        CoreCommand::CreateTask { spec: test_spec() },
        progress("task-1", 512, "downloading", "transfer"),
        CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "pause".into(),
        },
        progress("task-1", 768, "downloading", "transfer"),
        CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "resume".into(),
        },
        progress("task-1", 2048, "downloading", "transfer"),
        progress("task-1", 4096, "completed", "completed"),
        progress("task-1", 3072, "downloading", "transfer"),
        progress("missing-task", 512, "downloading", "transfer"),
    ] {
        let expected = runtime.handle(command.clone());
        let actual = core.handle(command).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(core.tasks(), runtime.list_tasks());
        // P0-1: steady active progress may stay in memory for up to
        // PROGRESS_PERSIST_INTERVAL; the stored row then still has the same
        // status and stage, and a flush makes the two identical.
        let stored = core.store().load_tasks().unwrap();
        if core.volatile_tasks.is_empty() {
            assert_eq!(stored, core.tasks());
        } else {
            for (row, live) in stored.iter().zip(core.tasks()) {
                assert_eq!(
                    (&row.task_id, &row.status, &row.stage),
                    (&live.task_id, &live.status, &live.stage)
                );
            }
            core.flush_volatile_progress().unwrap();
            assert_eq!(core.store().load_tasks().unwrap(), core.tasks());
        }
        assert_eq!(core.latest_sequence(), runtime.latest_sequence());
        assert_eq!(*core.event_notify.0.lock().unwrap(), core.latest_sequence());
    }
}

#[test]
fn worker_commit_wakes_subscriber_without_an_ipc_command() {
    let core = Arc::new(Mutex::new(PersistentCore::in_memory().unwrap()));
    let notify = core.lock().unwrap().event_notify();
    let guard = notify.0.lock().unwrap();
    let worker_core = Arc::clone(&core);
    let worker = std::thread::spawn(move || {
        worker_core
            .lock()
            .unwrap()
            .emit(crate::CoreEvent::Toast {
                level: hls_protocol::ToastLevel::Info,
                message: "worker completed".into(),
            })
            .unwrap();
    });
    let (sequence, timeout) = notify
        .1
        .wait_timeout_while(guard, std::time::Duration::from_secs(5), |sequence| {
            *sequence == 0
        })
        .unwrap();
    assert!(!timeout.timed_out());
    assert_eq!(*sequence, 1);
    drop(sequence);
    worker.join().unwrap();
    assert_eq!(core.lock().unwrap().events_after(0, 256).len(), 1);
}

#[test]
fn service_persists_commands_through_the_shared_boundary() {
    let mut core = PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::CreateTask {
        spec: TaskSpec {
            url: "https://example.test/file.bin".into(),
            resource_kind: ResourceKind::File,
            title: "File".into(),
            filename: "file.bin".into(),
            download_dir: String::new(),
            request_method: "GET".into(),
            credential_ref: None,
            replay_context_ref: None,
            concurrency: 8,
            checksum: None,
            expected_size: None,
            etag: String::new(),
            last_modified: String::new(),
            ..Default::default()
        },
    })
    .unwrap();
    assert_eq!(core.tasks().len(), 1);
    assert_eq!(core.store().load_tasks().unwrap(), core.tasks());
    assert_eq!(
        core.store().load_task_specs().unwrap()[0].1.url,
        "https://example.test/file.bin"
    );
}

#[test]
fn spec_updates_refresh_snapshot_and_task_log() {
    let mut core = PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    let mut spec = core.task_spec("task-1").unwrap().clone();
    spec.speed_limit_kib = 256;
    core.replace_spec("task-1", spec).unwrap();
    assert_eq!(core.tasks()[0].speed_limit_kib, 256);
    assert_eq!(core.store().load_tasks().unwrap()[0].speed_limit_kib, 256);

    core.handle(CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 1024,
        total_bytes: Some(4096),
        speed_bytes_per_sec: 512,
        stage: "transfer".into(),
        status: "downloading".into(),
    })
    .unwrap();
    let events = core
        .handle(CoreCommand::GetTaskLog {
            task_id: "task-1".into(),
        })
        .unwrap();
    assert!(matches!(
        &events[0].event,
        crate::CoreEvent::TaskLog { lines, .. }
            if lines.last().is_some_and(|line| line.contains("1024/4096"))
    ));
}

#[test]
fn file_store_restores_tasks_after_core_restart() {
    let path = std::env::temp_dir().join(format!(
        "hls-v6-core-restart-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let mut core = PersistentCore::open(&path).unwrap();
        core.handle(CoreCommand::CreateTask { spec: test_spec() })
            .unwrap();
        core.handle(CoreCommand::AssignQueue {
            task_ids: vec!["task-1".into()],
            queue_id: "night-media".into(),
        })
        .unwrap();
    }
    let mut reopened = PersistentCore::open(&path).unwrap();
    assert_eq!(reopened.tasks().len(), 1);
    assert_eq!(reopened.tasks()[0].task_id, "task-1");
    assert_eq!(reopened.tasks()[0].queue_id, "night-media");
    assert_eq!(
        reopened.runtime.task_spec("task-1").unwrap().url,
        "https://example.test/restart.bin"
    );
    assert_eq!(
        reopened.runtime.task_spec("task-1").unwrap().queue_id,
        "night-media"
    );
    assert_eq!(reopened.store().latest_sequence().unwrap(), 2);
    let events = reopened.handle(CoreCommand::Ping).unwrap();
    assert_eq!(events[0].sequence, 3);
    // Windows 上无法删除仍被 SQLite 持有的文件：先释放 owner 再清理，
    // 否则 `remove_file` 静默失败并在 %TEMP% 堆积测试数据库。
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn file_store_new_task_after_restart_never_reuses_a_restored_task_id() {
    // 重启后 next_task 必须从已恢复的 task-N 最大值继续（core_runtime.rs:54 的 max 折叠）。
    // 这条不变式没有任何测试钉住：一旦 counter 归零，新任务会拿到 task-1，
    // 与恢复出来的 task-1 撞号——同 id 两条不同任务，静默污染 store。
    let path = std::env::temp_dir().join(format!(
        "hls-v7-core-restart-idcollision-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let mut core = PersistentCore::open(&path).unwrap();
        core.handle(CoreCommand::CreateTask { spec: test_spec() })
            .unwrap();
    }
    let mut reopened = PersistentCore::open(&path).unwrap();
    assert_eq!(reopened.tasks().len(), 1);
    assert_eq!(reopened.tasks()[0].task_id, "task-1");
    // 重启后再建一条：必须拿到 task-2，绝不能回到 task-1。
    reopened
        .handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    let ids: Vec<String> = reopened
        .tasks()
        .iter()
        .map(|task| task.task_id.clone())
        .collect();
    assert_eq!(ids, vec!["task-1".to_string(), "task-2".to_string()]);
    // 再建一条，确认 counter 不是只跳过一次。
    reopened
        .handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    assert_eq!(reopened.tasks().len(), 3);
    assert_eq!(reopened.tasks()[2].task_id, "task-3");
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn queue_profile_removal_migrates_tasks_and_settings_together() {
    let mut core = PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    core.handle(CoreCommand::AssignQueue {
        task_ids: vec!["task-1".into()],
        queue_id: "removed".into(),
    })
    .unwrap();
    let profiles = serde_json::json!([{
        "id": "default",
        "name": "默认队列"
    }]);
    let values = BTreeMap::from([("queue_profiles".into(), profiles.clone())]);

    core.assign_queue_and_set_settings(
        vec!["task-1".into()],
        crate::DEFAULT_QUEUE_ID.into(),
        &values,
    )
    .unwrap();

    assert_eq!(core.tasks()[0].queue_id, crate::DEFAULT_QUEUE_ID);
    assert_eq!(
        core.store().setting_string("queue_profiles", "").unwrap(),
        profiles.to_string()
    );
}

#[test]
fn concurrent_media_push_is_failed_without_replacing_active_request() {
    let mut core = PersistentCore::in_memory().unwrap();
    let first = crate::MediaPushRequest {
        id: "push-first".into(),
        push_kind: "cast".into(),
        url: "https://example.test/first.mp4".into(),
        title: "First".into(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: None,
        mime_type: String::new(),
        created_at_ms: 1,
    };
    let second = crate::MediaPushRequest {
        id: "push-second".into(),
        push_kind: "tvbox".into(),
        url: "https://example.test/second.mp4".into(),
        title: "Second".into(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: None,
        mime_type: String::new(),
        created_at_ms: 2,
    };

    let admitted = core
        .handle(CoreCommand::RequestMediaPush {
            request: first.clone(),
        })
        .unwrap();
    assert!(admitted.iter().any(|event| matches!(
        &event.event,
        crate::CoreEvent::MediaPushRequested { request } if request.id == first.id
    )));

    let duplicate = core
        .handle(CoreCommand::RequestMediaPush {
            request: first.clone(),
        })
        .unwrap();
    assert!(duplicate.is_empty());

    let rejected = core
        .handle(CoreCommand::RequestMediaPush {
            request: second.clone(),
        })
        .unwrap();
    assert!(rejected.iter().any(|event| matches!(
        &event.event,
        crate::CoreEvent::MediaPushResolved { request }
            if request.id == second.id
                && request.status == "failed"
                && request.message.contains("已有投送请求")
    )));
    assert!(!rejected.iter().any(|event| matches!(
        &event.event,
        crate::CoreEvent::MediaPushRequested { request } if request.id == second.id
    )));

    let rows: Vec<crate::MediaPushRequest> = core
        .store()
        .load_handoffs()
        .unwrap()
        .into_iter()
        .filter_map(|row| serde_json::from_str(&row).ok())
        .collect();
    assert!(rows
        .iter()
        .any(|request| request.id == first.id && request.status == "pending"));
    assert!(rows
        .iter()
        .any(|request| request.id == second.id && request.status == "failed"));

    core.handle(CoreCommand::ResolveMediaPush {
        request_id: first.id.clone(),
        status: "done".into(),
        message: "ok".into(),
        location: String::new(),
    })
    .unwrap();
    let third = crate::MediaPushRequest {
        id: "push-third".into(),
        created_at_ms: 3,
        ..second
    };
    let next = core
        .handle(CoreCommand::RequestMediaPush { request: third })
        .unwrap();
    assert!(next
        .iter()
        .any(|event| matches!(event.event, crate::CoreEvent::MediaPushRequested { .. })));
}

#[test]
fn media_push_terminal_resolution_rehydrates_missing_runtime_request() {
    let mut core = PersistentCore::in_memory().unwrap();
    let request = crate::MediaPushRequest {
        id: "push-runtime-rehydrate".into(),
        push_kind: "cast".into(),
        url: "https://example.test/runtime-rehydrate.mp4".into(),
        title: "Runtime rehydrate".into(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: None,
        mime_type: String::new(),
        created_at_ms: 8,
    };
    core.handle(CoreCommand::RequestMediaPush {
        request: request.clone(),
    })
    .unwrap();
    core.runtime = CoreRuntime::new();

    let events = core
        .handle(CoreCommand::ResolveMediaPush {
            request_id: request.id.clone(),
            status: "done".into(),
            message: "sent".into(),
            location: "http://192.168.1.9/media/runtime-rehydrate".into(),
        })
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        &event.event,
        crate::CoreEvent::MediaPushResolved { request }
            if request.id == "push-runtime-rehydrate" && request.status == "done"
    )));
    let persisted = core
        .store()
        .load_handoffs()
        .unwrap()
        .into_iter()
        .filter_map(|encoded| serde_json::from_str::<crate::MediaPushRequest>(&encoded).ok())
        .find(|item| item.id == request.id)
        .unwrap();
    assert_eq!(persisted.status, "done");
    assert_eq!(persisted.message, "sent");
    assert_eq!(
        persisted.location,
        "http://192.168.1.9/media/runtime-rehydrate"
    );
}

#[test]
fn media_push_terminal_resolution_retry_is_idempotent_after_restart() {
    let path = std::env::temp_dir().join(format!(
        "hls-v7-media-push-terminal-retry-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let request = crate::MediaPushRequest {
        id: "push-terminal-retry".into(),
        push_kind: "cast".into(),
        url: "https://example.test/retry.mp4".into(),
        title: "Retry media".into(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: None,
        mime_type: String::new(),
        created_at_ms: 7,
    };
    let terminal = CoreCommand::ResolveMediaPush {
        request_id: request.id.clone(),
        status: "done".into(),
        message: "sent".into(),
        location: "http://192.168.1.8/media/retry".into(),
    };
    {
        let mut core = PersistentCore::open(&path).unwrap();
        core.handle(CoreCommand::RequestMediaPush {
            request: request.clone(),
        })
        .unwrap();
        let first = core.handle(terminal.clone()).unwrap();
        assert!(first.iter().any(|event| matches!(
            &event.event,
            crate::CoreEvent::MediaPushResolved { request }
                if request.id == "push-terminal-retry" && request.status == "done"
        )));
    }
    let mut reopened = PersistentCore::open(&path).unwrap();
    assert!(reopened.handle(terminal).unwrap().is_empty());
    let conflicting_retry = CoreCommand::ResolveMediaPush {
        request_id: request.id.clone(),
        status: "failed".into(),
        message: "late failure".into(),
        location: String::new(),
    };
    assert!(reopened.handle(conflicting_retry).unwrap().is_empty());
    let persisted = reopened
        .store()
        .load_handoffs()
        .unwrap()
        .into_iter()
        .filter_map(|encoded| serde_json::from_str::<crate::MediaPushRequest>(&encoded).ok())
        .find(|item| item.id == request.id)
        .unwrap();
    assert_eq!(persisted.status, "done");
    assert_eq!(persisted.message, "sent");
    assert_eq!(persisted.location, "http://192.168.1.8/media/retry");
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn file_store_restores_pending_media_push_after_core_restart() {
    let path = std::env::temp_dir().join(format!(
        "hls-v7-media-push-restart-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let request = crate::MediaPushRequest {
        id: "push-restart".into(),
        push_kind: "tvbox".into(),
        url: "https://example.test/media.mp4".into(),
        title: "Restart media".into(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: None,
        mime_type: String::new(),
        created_at_ms: 1,
    };
    {
        let mut core = PersistentCore::open(&path).unwrap();
        core.handle(CoreCommand::RequestMediaPush {
            request: request.clone(),
        })
        .unwrap();
    }
    let mut reopened = PersistentCore::open(&path).unwrap();
    let events = reopened
        .handle(CoreCommand::ResolveMediaPush {
            request_id: request.id.clone(),
            status: "done".into(),
            message: "ok".into(),
            location: "http://127.0.0.1:9978".into(),
        })
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        event.event,
        crate::CoreEvent::MediaPushResolved { ref request } if request.id == "push-restart" && request.status == "done"
    )));
    // 见 `file_store_restores_tasks_after_core_restart`：先释放 owner 再删除。
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn side_rows_and_checkpoint_commit_and_restore_together() {
    let path = std::env::temp_dir().join(format!(
        "hls-v7-side-row-transaction-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let handoff_id = "handoff-transaction";
    let push = crate::MediaPushRequest {
        id: "push-transaction".into(),
        push_kind: "tvbox".into(),
        url: "https://example.test/media.mp4".into(),
        title: "Media".into(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: None,
        mime_type: String::new(),
        created_at_ms: 2,
    };
    {
        let mut core = PersistentCore::open(&path).unwrap();
        core.store_mut()
            .save_handoff(
                handoff_id,
                &serde_json::json!({
                    "id": handoff_id,
                    "status": "pending",
                    "created_at_ms": 1
                })
                .to_string(),
                "pending",
                None,
                1,
            )
            .unwrap();
        core.emit(crate::CoreEvent::HandoffResolved {
            handoff_id: handoff_id.into(),
            task_id: None,
        })
        .unwrap();
        core.emit(crate::CoreEvent::MediaPushRequested {
            request: push.clone(),
        })
        .unwrap();
        assert_eq!(core.store().latest_sequence().unwrap(), 2);
    }

    let reopened = PersistentCore::open(&path).unwrap();
    assert_eq!(reopened.latest_sequence(), 2);
    assert!(reopened.pending_handoff(handoff_id).is_none());
    let rows: Vec<serde_json::Value> = reopened
        .store()
        .load_handoffs()
        .unwrap()
        .into_iter()
        .map(|row| serde_json::from_str(&row).unwrap())
        .collect();
    assert!(rows.iter().any(|row| {
        row.get("id").and_then(serde_json::Value::as_str) == Some(handoff_id)
            && row.get("status").and_then(serde_json::Value::as_str) == Some("rejected")
    }));
    assert!(rows.iter().any(|row| {
        row.get("id").and_then(serde_json::Value::as_str) == Some(push.id.as_str())
            && row.get("status").and_then(serde_json::Value::as_str) == Some("pending")
    }));
    // 见 `file_store_restores_tasks_after_core_restart`：先释放 owner 再删除。
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

#[test]
fn verification_and_mirror_results_survive_core_restart() {
    let path = std::env::temp_dir().join(format!(
        "hls-v7-verification-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let mut core = PersistentCore::open(&path).unwrap();
        let mut spec = test_spec();
        spec.checksum = Some("sha256:abc".into());
        spec.mirrors = vec!["https://mirror.example.test/restart.bin".into()];
        core.handle(CoreCommand::CreateTask { spec }).unwrap();
        core.set_checksum_result("task-1", "SHA-256".into(), "def".into(), false)
            .unwrap();
        core.set_av_scan_result(
            "task-1",
            AvScanStatus {
                state: "clean".into(),
                engine: "Windows Defender".into(),
                detail: "scan completed".into(),
            },
        )
        .unwrap();
        core.set_mirror_result(
            "task-1",
            vec![MirrorStatus {
                url: "https://mirror.example.test/restart.bin".into(),
                final_url: "https://cdn.example.test/restart.bin".into(),
                state: "active".into(),
                detail: "下载已使用此地址".into(),
                ranges: true,
            }],
        )
        .unwrap();
    }
    let reopened = PersistentCore::open(&path).unwrap();
    let task = &reopened.tasks()[0];
    assert_eq!(task.checksum_algorithm, "SHA-256");
    assert_eq!(task.checksum_actual, "def");
    assert_eq!(task.checksum_verified, Some(false));
    assert_eq!(task.av_scan.as_ref().unwrap().state, "clean");
    assert_eq!(task.mirror_status[0].state, "active");
    assert!(task.mirror_status[0].ranges);
    // 见 `file_store_restores_tasks_after_core_restart`：先释放 owner 再删除。
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

fn temp_db(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "hls-core-{name}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn remove_db(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

fn active_progress(bytes: u64) -> CoreCommand {
    CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: bytes,
        total_bytes: Some(1 << 20),
        speed_bytes_per_sec: 1024,
        stage: "transfer".into(),
        status: "downloading".into(),
    }
}

fn stored_bytes(core: &PersistentCore) -> u64 {
    core.store().load_tasks().unwrap()[0].downloaded_bytes
}

#[test]
fn poisoned_core_restores_committed_state_and_existing_notification_channels() {
    let coordinator = crate::CoreCoordinator::new(PersistentCore::in_memory().unwrap());
    let (bridge, notify, cursor) = {
        let mut core = coordinator.lock().unwrap();
        core.handle(CoreCommand::CreateTask { spec: test_spec() })
            .unwrap();
        core.admit_handoff(&browser_admission("pending", "request"))
            .unwrap();
        core.handle(active_progress(100)).unwrap();
        core.handle(active_progress(200)).unwrap();
        assert_eq!(stored_bytes(&core), 100);
        (
            core.presenter_bridge(),
            core.event_notify(),
            core.latest_sequence(),
        )
    };
    let _subscriber = bridge.enter_subscriber(true);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut core = coordinator.lock().unwrap();
        // Simulate an unwind between the runtime mutation and its durable commit.
        core.runtime
            .handle(CoreCommand::CreateTask { spec: test_spec() });
        panic!("interrupted command under Core lock");
    }))
    .is_err());
    assert!(coordinator.core().is_poisoned());

    let mut core = coordinator.lock().unwrap();
    assert!(!coordinator.core().is_poisoned());
    assert_eq!(core.tasks().len(), 1);
    assert_eq!(core.snapshot("task-1").unwrap().downloaded_bytes, 100);
    assert_eq!(core.task_spec("task-1").unwrap().url, test_spec().url);
    assert!(core.pending_handoff("pending").is_some());
    assert!(core.volatile_tasks.is_empty());
    assert!(Arc::ptr_eq(&bridge, &core.presenter_bridge()));
    assert!(bridge.has_ui_subscribers());
    assert!(Arc::ptr_eq(&notify, &core.event_notify()));
    assert_eq!(*notify.0.lock().unwrap(), core.latest_sequence());
    assert!(core.event_batch_after(cursor).unwrap().resync_required);
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    assert!(core.snapshot("task-2").is_some());
}

#[test]
fn poisoned_core_remains_unavailable_until_durable_state_can_be_read() {
    let coordinator = crate::CoreCoordinator::new(PersistentCore::in_memory().unwrap());
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut core = coordinator.lock().unwrap();
        core.handle(CoreCommand::CreateTask { spec: test_spec() })
            .unwrap();
        core.handle(active_progress(100)).unwrap();
        core.handle(active_progress(200)).unwrap();
        core.store()
            .connection
            .execute_batch("ALTER TABLE task_specs RENAME TO unavailable_task_specs;")
            .unwrap();
        core.runtime.handle(active_progress(999));
        panic!("Core state unavailable during recovery");
    }))
    .is_err());
    assert!(coordinator.lock().is_err());
    let shared = coordinator.core();
    assert!(shared.is_poisoned());
    {
        let core = shared.lock().err().unwrap().into_inner();
        assert!(core.volatile_tasks.is_empty());
        assert_eq!(stored_bytes(&core), 100);
        core.store()
            .connection
            .execute_batch("ALTER TABLE unavailable_task_specs RENAME TO task_specs;")
            .unwrap();
    }
    assert!(coordinator.lock().is_ok());
    assert!(!shared.is_poisoned());
}

#[test]
fn steady_progress_is_published_in_memory_and_persisted_on_state_change() {
    let mut core = PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    // The first active update changes status (queued -> downloading) and is written.
    core.handle(active_progress(100)).unwrap();
    assert_eq!(stored_bytes(&core), 100);
    let before = core.latest_sequence();
    let events = core.handle(active_progress(200)).unwrap();
    // Same event name and sequence contract for subscribers ...
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].sequence, before + 1);
    assert!(matches!(
        &events[0].event,
        crate::CoreEvent::TaskProgress { snapshot } if snapshot.downloaded_bytes == 200
    ));
    assert_eq!(core.events_after(before, 16), events);
    assert_eq!(*core.event_notify.0.lock().unwrap(), before + 1);
    assert_eq!(core.snapshot("task-1").unwrap().downloaded_bytes, 200);
    // ... but SQLite keeps the last written row, with the checkpoint reserved ahead.
    assert_eq!(stored_bytes(&core), 100);
    assert!(core.store().latest_sequence().unwrap() > before);
    for bytes in 300..320 {
        core.handle(active_progress(bytes)).unwrap();
    }
    assert_eq!(stored_bytes(&core), 100);
    // A state change writes the newest in-memory bytes at once.
    core.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "pause".into(),
    })
    .unwrap();
    assert_eq!(stored_bytes(&core), 319);
    assert_eq!(core.store().load_tasks().unwrap(), core.tasks());
    assert!(core.volatile_tasks.is_empty());
}

#[test]
fn steady_progress_reaches_sqlite_after_the_persist_interval() {
    let mut core = PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    core.handle(active_progress(100)).unwrap();
    core.handle(active_progress(200)).unwrap();
    assert_eq!(stored_bytes(&core), 100);
    let aged = Instant::now()
        .checked_sub(PROGRESS_PERSIST_INTERVAL + Duration::from_millis(10))
        .unwrap();
    core.persisted_progress.get_mut("task-1").unwrap().at = aged;
    core.handle(active_progress(300)).unwrap();
    assert_eq!(stored_bytes(&core), 300);
    // The event checkpoint is monotonic so persisting progress never
    // regresses a previously reserved volatile sequence window.
    assert!(core.store().latest_sequence().unwrap() >= core.latest_sequence());
    // A stage change inside the interval is written too.
    let merging = CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 400,
        total_bytes: Some(1 << 20),
        speed_bytes_per_sec: 0,
        stage: "merging".into(),
        status: "merging".into(),
    };
    core.handle(merging).unwrap();
    assert_eq!(stored_bytes(&core), 400);
}

#[test]
fn crash_after_volatile_progress_never_reuses_a_published_sequence() {
    let path = temp_db("volatile-crash");
    let published = {
        let mut core = PersistentCore::open(&path).unwrap();
        core.handle(CoreCommand::CreateTask { spec: test_spec() })
            .unwrap();
        core.handle(active_progress(100)).unwrap();
        let mut last = 0;
        for bytes in 200..210 {
            last = core.handle(active_progress(bytes)).unwrap()[0].sequence;
        }
        // Suppress only the orderly snapshot flush. Close the writer and DB
        // normally so this crash-state fixture leaks neither handles nor threads.
        core.volatile_tasks.clear();
        drop(core);
        last
    };
    let mut reopened = PersistentCore::open(&path).unwrap();
    assert!(reopened.latest_sequence() >= published);
    assert_eq!(stored_bytes(&reopened), 100);
    let next = reopened.handle(CoreCommand::Ping).unwrap();
    assert!(next[0].sequence > published);
    drop(reopened);
    remove_db(&path);
}

#[test]
fn orderly_drop_flushes_volatile_progress() {
    let path = temp_db("volatile-flush");
    let published = {
        let mut core = PersistentCore::open(&path).unwrap();
        core.handle(CoreCommand::CreateTask { spec: test_spec() })
            .unwrap();
        core.handle(active_progress(100)).unwrap();
        core.handle(active_progress(250)).unwrap()[0].sequence
    };
    let mut reopened = PersistentCore::open(&path).unwrap();
    assert_eq!(stored_bytes(&reopened), 250);
    assert_eq!(reopened.tasks()[0].downloaded_bytes, 250);
    let next = reopened.handle(CoreCommand::Ping).unwrap();
    assert!(next[0].sequence > published);
    drop(reopened);
    remove_db(&path);
}

fn age_persisted(core: &mut PersistentCore) {
    let aged = Instant::now()
        .checked_sub(PROGRESS_PERSIST_INTERVAL + Duration::from_millis(10))
        .unwrap();
    core.persisted_progress.get_mut("task-1").unwrap().at = aged;
}

fn row_sequence(path: &std::path::Path) -> (u64, u64) {
    let connection = rusqlite::Connection::open(path).unwrap();
    let (json, sequence): (String, i64) = connection
        .query_row(
            "SELECT snapshot_json, event_sequence FROM tasks WHERE task_id = 'task-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let snapshot: TaskSnapshot = serde_json::from_str(&json).unwrap();
    (snapshot.downloaded_bytes, sequence as u64)
}

#[test]
fn flush_does_not_block_later_periodic_progress() {
    let path = temp_db("flush-then-progress");
    let mut core = PersistentCore::open(&path).unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    core.handle(active_progress(100)).unwrap();
    core.handle(active_progress(200)).unwrap();
    core.flush_volatile_progress().unwrap();
    age_persisted(&mut core);
    let sequence = core.handle(active_progress(300)).unwrap()[0].sequence;
    core.wait_progress_writer_idle();
    let row = row_sequence(&path);
    drop(core);
    remove_db(&path);
    assert_eq!(row, (300, sequence));
}

#[test]
fn periodic_progress_write_runs_off_the_core_lock_on_the_writer_thread() {
    let path = temp_db("progress-writer");
    let mut core = PersistentCore::open(&path).unwrap();
    assert!(
        core.progress_writer.is_some(),
        "file-backed Core starts the writer"
    );
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    core.handle(active_progress(100)).unwrap();
    core.handle(active_progress(200)).unwrap(); // volatile, reserves sequences
    age_persisted(&mut core);
    // Another connection holds the SQLite write lock: a synchronous write
    // would now wait for the busy timeout. The periodic write must not.
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    let events = core.handle(active_progress(300)).unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "periodic progress waited on SQLite under the Core lock"
    );
    let sequence = events[0].sequence;
    assert_eq!(core.snapshot("task-1").unwrap().downloaded_bytes, 300);
    assert!(
        core.store().latest_sequence().unwrap() >= sequence,
        "sequence reserved before publish"
    );
    blocker.execute_batch("COMMIT").unwrap();
    drop(blocker);
    core.wait_progress_writer_idle();
    assert_eq!(row_sequence(&path), (300, sequence));
    assert_eq!(core.progress_writer.as_ref().unwrap().written(), 1);
    // The persist interval restarted with the queued write.
    let events = core.handle(active_progress(400)).unwrap();
    core.wait_progress_writer_idle();
    assert_eq!(row_sequence(&path).0, 300);
    assert!(events[0].sequence > sequence);
    drop(core);
    // Orderly drop still flushes the newest in-memory bytes.
    let reopened = PersistentCore::open(&path).unwrap();
    assert_eq!(stored_bytes(&reopened), 400);
    drop(reopened);
    remove_db(&path);
}

#[test]
fn queued_periodic_row_never_overwrites_newer_state_or_resurrects_a_task() {
    let path = temp_db("progress-writer-order");
    let mut core = PersistentCore::open(&path).unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    core.handle(active_progress(100)).unwrap();
    let stale = core.snapshot("task-1").unwrap().clone();
    let stale_sequence = core.latest_sequence();
    core.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "pause".into(),
    })
    .unwrap();
    let paused = row_sequence(&path);
    let logs_before = core.store().load_task_log("task-1", 500).unwrap();
    // A row queued before the pause but written after it is ignored.
    let mut writer = core.store().open_progress_writer_connection().unwrap();
    let mut downloading = stale.clone();
    downloading.downloaded_bytes = 150;
    downloading
        .log_tail
        .push("downloading transfer 150/1048576".into());
    let applied = crate::store::write_progress_rows(
        &mut writer,
        &[crate::store::ProgressRow {
            snapshot: downloading.clone(),
            sequence: stale_sequence,
        }],
    )
    .unwrap();
    assert_eq!(applied, 0);
    assert_eq!(row_sequence(&path), paused);
    assert_eq!(core.store().load_tasks().unwrap()[0].status, "paused");
    assert_eq!(
        core.store().load_task_log("task-1", 500).unwrap(),
        logs_before
    );
    // ... and a deleted task is not re-created by a late row.
    core.handle(CoreCommand::TaskAction {
        task_id: "task-1".into(),
        action: "delete".into(),
    })
    .unwrap();
    assert!(core.store().load_tasks().unwrap().is_empty());
    let applied = crate::store::write_progress_rows(
        &mut writer,
        &[crate::store::ProgressRow {
            snapshot: downloading,
            sequence: u64::from(u32::MAX),
        }],
    )
    .unwrap();
    assert_eq!(applied, 0);
    assert!(core.store().load_tasks().unwrap().is_empty());
    drop(writer);
    drop(core);
    remove_db(&path);
}

#[test]
fn writer_connection_and_core_connection_write_concurrently_without_busy_errors() {
    let path = temp_db("progress-writer-busy");
    let mut core = PersistentCore::open(&path).unwrap();
    core.handle(CoreCommand::CreateTask { spec: test_spec() })
        .unwrap();
    core.handle(active_progress(100)).unwrap();
    let snapshot = core.snapshot("task-1").unwrap().clone();
    let base = core.latest_sequence();
    let mut writer = core.store().open_progress_writer_connection().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut writes = 0u64;
        let mut sequence = base;
        while !thread_stop.load(std::sync::atomic::Ordering::SeqCst) {
            sequence += 1;
            let mut snapshot = snapshot.clone();
            snapshot.downloaded_bytes = sequence;
            crate::store::write_progress_rows(
                &mut writer,
                &[crate::store::ProgressRow { snapshot, sequence }],
            )
            .unwrap();
            writes += 1;
            // The real writer commits batches between queue waits; a
            // zero-gap loop only measures SQLite busy-handler fairness.
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        writes
    });
    // Read-then-write transactions on the Core connection (settings,
    // events) must wait for the writer instead of failing.
    for index in 0..40 {
        core.store_mut()
            .set_setting("download_speed_limit_kib", index)
            .unwrap();
        core.handle(CoreCommand::Ping).unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(handle.join().unwrap() > 0);
    drop(core);
    remove_db(&path);
}

#[test]
fn cross_queue_assign_of_live_task_into_idle_queue_clears_stale_batch_disrupted() {
    let mut core = PersistentCore::in_memory().unwrap();
    // 1. Create and fail a task in `night` so `batch_disrupted["night"]` is populated
    // and `night` subsequently has zero live work.
    let mut night_failed = test_spec();
    night_failed.queue_id = "night".into();
    night_failed.url = "https://example.test/night-fail.bin".into();
    core.handle(CoreCommand::CreateTask { spec: night_failed })
        .unwrap();
    core.report_failure(
        "task-1",
        crate::TaskFailure {
            code: "HTTP_500".into(),
            message: "HTTP 500".into(),
            stage: "transfer".into(),
            url: "https://example.test/night-fail.bin".into(),
            hint: String::new(),
            http_status: Some(500),
            attempt: 1,
        },
    )
    .unwrap();
    assert!(core
        .batch_disrupted_for_queue("night")
        .is_some_and(|ids| ids.contains("task-1")));

    // 2. Create a live (`queued`) task in `default`, then move it to idle `night` via `AssignQueue`.
    let mut moving = test_spec();
    moving.queue_id = "default".into();
    moving.url = "https://example.test/moving-live.bin".into();
    core.handle(CoreCommand::CreateTask { spec: moving })
        .unwrap();
    assert_eq!(core.snapshot("task-2").unwrap().status, "queued");

    core.handle(CoreCommand::AssignQueue {
        task_ids: vec!["task-2".into()],
        queue_id: "night".into(),
    })
    .unwrap();
    assert!(
        core.batch_disrupted_for_queue("night").is_none(),
        "moving live work into an idle queue must start a fresh batch and clear stale batch_disrupted"
    );

    // 3. Also verify `assign_queue_and_set_settings` (e.g. orphan migration on queue deletion)
    // clears stale `batch_disrupted` on an idle `default` queue.
    let mut default_failed = test_spec();
    default_failed.queue_id = "default".into();
    default_failed.url = "https://example.test/default-fail.bin".into();
    core.handle(CoreCommand::CreateTask {
        spec: default_failed,
    })
    .unwrap();
    core.report_failure(
        "task-3",
        crate::TaskFailure {
            code: "HTTP_502".into(),
            message: "HTTP 502".into(),
            stage: "transfer".into(),
            url: "https://example.test/default-fail.bin".into(),
            hint: String::new(),
            http_status: Some(502),
            attempt: 1,
        },
    )
    .unwrap();
    assert!(core
        .batch_disrupted_for_queue("default")
        .is_some_and(|ids| ids.contains("task-3")));

    core.assign_queue_and_set_settings(vec!["task-2".into()], "default".into(), &BTreeMap::new())
        .unwrap();
    assert!(
        core.batch_disrupted_for_queue("default").is_none(),
        "assign_queue_and_set_settings moving live task into idle default queue must clear stale batch_disrupted"
    );
}

#[test]
fn quick_handoff_detects_ts_target_conflict_when_hls_remux_is_disabled() {
    let mut core = PersistentCore::in_memory().unwrap();
    let mut existing_ts = test_spec();
    existing_ts.url = "https://cdn.example.test/files/clip.ts".into();
    existing_ts.filename = "clip.ts".into();
    existing_ts.download_dir = r"D:\Downloads".into();
    core.handle(CoreCommand::CreateTask { spec: existing_ts })
        .unwrap();

    let hls_offer = crate::ResourceOffer {
        url: "https://cdn.example.test/hls/clip.m3u8".into(),
        filename: "clip.m3u8".into(),
        resource_kind: ResourceKind::Hls,
        ..Default::default()
    };
    let hls_spec = TaskSpec {
        url: hls_offer.url.clone(),
        resource_kind: ResourceKind::Hls,
        filename: "clip.m3u8".into(),
        download_dir: r"D:\Downloads".into(),
        ..Default::default()
    };
    assert!(
        !core.has_quick_handoff_duplicate_conflict(&hls_offer, &hls_spec),
        "with remux enabled (default), HLS clip.m3u8 targets clip.mp4 and does not collide with clip.ts"
    );

    core.store_mut()
        .set_setting("hls_remux_ts_to_mp4", false)
        .unwrap();
    assert!(
        core.has_quick_handoff_duplicate_conflict(&hls_offer, &hls_spec),
        "with remux disabled, HLS clip.m3u8 can publish clip.ts and must conflict with existing clip.ts"
    );
}

#[test]
fn quick_handoff_detects_active_hls_targets_after_remux_setting_changes() {
    for (kind, status) in [
        (ResourceKind::Hls, "downloading"),
        (ResourceKind::Live, "recording"),
        (ResourceKind::Hls, "merging"),
        (ResourceKind::Live, "checking"),
    ] {
        let mut core = PersistentCore::in_memory().unwrap();
        core.store_mut()
            .set_setting("hls_remux_ts_to_mp4", false)
            .unwrap();
        core.handle(CoreCommand::CreateTask {
            spec: TaskSpec {
                url: "https://cdn.example.test/hls/clip.m3u8".into(),
                resource_kind: kind,
                filename: "clip.m3u8".into(),
                download_dir: r"D:\Downloads".into(),
                ..Default::default()
            },
        })
        .unwrap();
        core.handle(CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 1024,
            total_bytes: None,
            speed_bytes_per_sec: 0,
            stage: "transfer".into(),
            status: status.into(),
        })
        .unwrap();
        core.store_mut()
            .set_setting("hls_remux_ts_to_mp4", true)
            .unwrap();

        for filename in ["clip.ts", "clip.mp4", "other.ts"] {
            let offer = crate::ResourceOffer {
                url: format!("https://cdn.example.test/files/{filename}"),
                filename: filename.into(),
                resource_kind: ResourceKind::File,
                ..Default::default()
            };
            let mut spec = TaskSpec {
                url: offer.url.clone(),
                filename: filename.into(),
                download_dir: r"D:\Downloads".into(),
                ..Default::default()
            };
            assert_eq!(
                core.has_quick_handoff_duplicate_conflict(&offer, &spec),
                filename != "other.ts",
                "{kind:?} {status}: {filename}"
            );
            spec.download_dir = r"D:\Other".into();
            assert!(!core.has_quick_handoff_duplicate_conflict(&offer, &spec));
        }
    }
}

fn test_spec() -> TaskSpec {
    TaskSpec {
        url: "https://example.test/restart.bin".into(),
        resource_kind: ResourceKind::File,
        title: "Restart".into(),
        filename: "restart.bin".into(),
        download_dir: String::new(),
        request_method: "GET".into(),
        credential_ref: None,
        replay_context_ref: None,
        concurrency: 4,
        checksum: None,
        expected_size: None,
        etag: String::new(),
        last_modified: String::new(),
        ..Default::default()
    }
}
