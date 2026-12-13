use super::*;
use crate::{CoreCommand, CoreRuntime, ResourceKind, TaskSpec};

fn spec() -> TaskSpec {
    TaskSpec {
        url: "https://example.test/archive.zip".into(),
        resource_kind: ResourceKind::File,
        title: "Archive".into(),
        filename: "archive.zip".into(),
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
    }
}

#[test]
fn current_schema_and_task_snapshots_roundtrip() {
    let mut store = CoreStore::in_memory().unwrap();
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    let mut runtime = CoreRuntime::new();
    let mut task = spec();
    task.queue_id = "night-media".into();
    let events = runtime.handle(CoreCommand::CreateTask { spec: task });
    store.apply_events(&events).unwrap();
    let restored = store.load_tasks().unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].filename, "archive.zip");
    assert_eq!(restored[0].queue_id, "night-media");
}

#[test]
fn repeated_progress_logs_keep_the_latest_500_and_other_tasks() {
    let mut store = CoreStore::in_memory().unwrap();
    let mut runtime = CoreRuntime::new();
    let created = runtime.handle(CoreCommand::CreateTask { spec: spec() });
    store.apply_events(&created).unwrap();
    let snapshot = store.load_tasks().unwrap().remove(0);
    let mut other = snapshot.clone();
    other.task_id = "unrelated-task".into();
    let transaction = store.connection.transaction().unwrap();
    append_task_log(&transaction, &other, "error", "keep this error").unwrap();
    for index in 0..505 {
        let message = format!("progress {index}");
        append_task_log(&transaction, &snapshot, "progress", &message).unwrap();
        append_task_log(&transaction, &snapshot, "progress", &message).unwrap();
    }
    transaction.commit().unwrap();
    let logs = store.load_task_log(&snapshot.task_id, 500).unwrap();
    assert_eq!(logs.len(), 500);
    assert_eq!(logs.first().unwrap(), "progress 5");
    assert_eq!(logs.last().unwrap(), "progress 504");
    assert_eq!(
        store.load_task_log(&other.task_id, 500).unwrap(),
        vec!["keep this error"]
    );
}

#[test]
fn handoff_queries_filter_in_sql_and_tolerate_legacy_invalid_json() {
    let mut store = CoreStore::in_memory().unwrap();
    store
        .save_handoff("bad", "legacy invalid JSON", "failed", None, 1)
        .unwrap();
    store
        .save_handoff(
            "done",
            r#"{"request_id":"client-old"}"#,
            "accepted",
            None,
            2,
        )
        .unwrap();
    store
        .save_handoff(
            "active",
            r#"{"request_id":"client-new"}"#,
            "pending",
            None,
            3,
        )
        .unwrap();
    assert_eq!(
        store
            .query_handoffs(None, Some("client-new"), false)
            .unwrap(),
        vec![r#"{"request_id":"client-new"}"#]
    );
    assert!(store
        .query_handoffs(Some("done"), None, true)
        .unwrap()
        .is_empty());
    assert!(store
        .query_handoffs(Some("active"), Some("client-old"), false)
        .unwrap()
        .is_empty());
    assert_eq!(
        store.query_handoffs(None, None, true).unwrap(),
        vec![r#"{"request_id":"client-new"}"#]
    );
    assert_eq!(store.load_handoffs().unwrap().len(), 3);
}

#[test]
fn handoff_pages_preserve_order_and_bound_escaped_wire_bytes() {
    let mut store = CoreStore::in_memory().unwrap();
    for index in 0..70 {
        let status = if index == 12 { "accepted" } else { "pending" };
        let encoded = serde_json::json!({
            "id": format!("page-{index}"), "request_id": "page-client",
            "title": if index < 3 { "\\\"".repeat(120 * 1024) } else { String::new() },
            "status": status,
        })
        .to_string();
        store
            .save_handoff(
                &format!("page-{index}"),
                &encoded,
                status,
                None,
                if index < 3 { 2 } else { 1 },
            )
            .unwrap();
    }
    let mut after = None;
    let mut seen = Vec::new();
    let mut pages = 0;
    loop {
        let (items, next) = store
            .query_handoffs_page(None, Some("page-client"), true, after)
            .unwrap();
        assert!(items.len() <= 64);
        let wire = crate::core_ipc::encode_message(&crate::CorePipeResponse::Handoffs {
            request_id: 1,
            items: items.clone(),
            next,
        })
        .unwrap();
        assert!(wire.len() <= crate::core_ipc::V7_PIPE_MAX_FRAME + 4);
        seen.extend(items.iter().map(|item| {
            serde_json::from_str::<serde_json::Value>(item).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        }));
        pages += 1;
        match next {
            Some(key) => {
                assert!(after.is_none_or(|previous| key > previous));
                after = Some(key);
            }
            None => break,
        }
    }
    let expected: Vec<_> = (3..70)
        .filter(|index| *index != 12)
        .chain(0..3)
        .map(|index| format!("page-{index}"))
        .collect();
    assert_eq!(seen, expected);
    assert!(pages > 1);
    let (one, next) = store
        .query_handoffs_page(Some("page-0"), None, true, None)
        .unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(next, None);
    store
        .save_handoff(
            "too-large",
            &"x".repeat(crate::core_ipc::V7_PIPE_MAX_FRAME),
            "pending",
            None,
            3,
        )
        .unwrap();
    assert!(store
        .query_handoffs_page(Some("too-large"), None, true, None)
        .unwrap_err()
        .contains("单帧"));
}

#[test]
fn theme_mode_defaults_to_system_and_preserves_explicit_choice() {
    let mut store = CoreStore::in_memory().unwrap();
    assert_eq!(store.theme_mode().unwrap(), "system");
    store.set_setting("theme_mode", "dark").unwrap();
    assert_eq!(store.theme_mode().unwrap(), "dark");
    store.set_setting("theme_mode", "").unwrap();
    assert_eq!(store.theme_mode().unwrap(), "system");
}

#[test]
fn settings_use_typed_fallbacks_for_invalid_values() {
    let mut store = CoreStore::in_memory().unwrap();
    assert!(store.setting_bool("missing", true).unwrap());
    assert_eq!(store.setting_u64("missing", 42).unwrap(), 42);
    assert_eq!(
        store.setting_string("missing", "default").unwrap(),
        "default"
    );
    store
        .connection
        .execute(
            "INSERT INTO settings(key, value_json) VALUES ('invalid', 'not-json')",
            [],
        )
        .unwrap();
    assert!(store.setting_bool("invalid", true).unwrap());
    assert_eq!(store.setting_u64("invalid", 42).unwrap(), 42);
    assert_eq!(
        store.setting_string("invalid", "default").unwrap(),
        "default"
    );
    store.set_setting("wrong_type", "text").unwrap();
    assert!(!store.setting_bool("wrong_type", false).unwrap());
    assert_eq!(store.setting_u64("wrong_type", 42).unwrap(), 42);
    assert_eq!(
        store.setting_string("wrong_type", "default").unwrap(),
        "text"
    );
    store.set_setting("list", vec!["a"]).unwrap();
    assert_eq!(store.setting_string("list", "").unwrap(), r#"["a"]"#);
}

#[test]
fn first_open_seeds_a_complete_wal_database_and_preserves_existing_files() {
    let root = std::env::temp_dir().join(format!(
        "hls-seed-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let path = root.join("data.db");
    let journal = root.join("data.db-journal");
    fs::write(&journal, b"pending").unwrap();
    seed_server_database(&path).unwrap();
    assert!(!path.exists());
    fs::remove_file(journal).unwrap();

    // Inspect before CoreStore::open gets a chance to repair an incomplete template.
    seed_server_database(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    let text = |sql| {
        db.query_row(sql, [], |row| row.get::<_, String>(0))
            .unwrap()
    };
    assert_eq!(text("PRAGMA integrity_check"), "ok");
    assert_eq!(text("PRAGMA journal_mode"), "wal");
    let tasks: i64 = db
        .query_row("SELECT count(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tasks, 0);
    let version: u32 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    db.execute_batch("CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES ('keep');")
        .unwrap();
    drop(db);
    seed_server_database(&path).unwrap();
    let store = CoreStore::open(&path).unwrap();
    let saved: String = store
        .connection
        .query_row("SELECT value FROM sentinel", [], |row| row.get(0))
        .unwrap();
    assert_eq!(saved, "keep");
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn settings_are_typed_and_persistent() {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-settings-reopen-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let database = root.join("data.db");
    let mut store = CoreStore::open(&database).unwrap();
    store.set_setting("takeover_enabled", false).unwrap();
    store.set_setting("minimum_bytes", 42_u64).unwrap();
    let observer = Connection::open(&database).unwrap();
    let data_version = || {
        observer
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    // 先建立观察连接，关闭写连接后再取基线，避免把关闭时的 checkpoint 算成重开写入。
    let _ = data_version();
    drop(store);
    let before = data_version();
    let reopened = CoreStore::open(&database).unwrap();
    assert!(!reopened.setting_bool("takeover_enabled", true).unwrap());
    assert_eq!(reopened.setting_u64("minimum_bytes", 0).unwrap(), 42);
    assert_eq!(
        data_version(),
        before,
        "reopening the current schema must not commit a write"
    );
    drop(reopened);
    drop(observer);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn schema_failure_rolls_back_tables_and_version() {
    for version in [0, CURRENT_SCHEMA_VERSION] {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE tasks (wrong_column TEXT); INSERT INTO tasks VALUES ('preserve');",
            )
            .unwrap();
        connection
            .pragma_update(None, "user_version", version)
            .unwrap();
        let mut store = CoreStore {
            connection,
            path: None,
            settings_version: Arc::new(AtomicU64::new(1)),
        };
        assert!(store.initialize(version).is_err());
        assert_eq!(store.schema_version().unwrap(), version);
        let tables: i64 = store.connection.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('crawl_projects', 'task_specs')", [], |row| row.get(0)
        ).unwrap();
        assert_eq!(tables, 0);
        let preserved: String = store
            .connection
            .query_row("SELECT wrong_column FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(preserved, "preserve");
    }
}

#[test]
fn open_rejects_unexpected_existing_schema_version() {
    for version in [6, 99] {
        let path = std::env::temp_dir().join(format!(
            "hls-v7-schema-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let connection = Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "user_version", version)
            .unwrap();
        drop(connection);

        let error = match CoreStore::open(&path) {
            Ok(_) => panic!("expected open to refuse unexpected schema version"),
            Err(error) => error,
        };
        assert!(error.contains("unsupported schema version"), "{error}");
        let _ = fs::remove_file(&path);
    }
}

#[test]
fn task_export_advances_sequence_without_persisting_payload_as_a_task() {
    let mut store = CoreStore::in_memory().unwrap();
    store
        .apply_events(&[EventEnvelope {
            sequence: 12,
            event: CoreEvent::TaskExport {
                format: "json".into(),
                data: "{\"tasks\":[]}".into(),
                task_count: 0,
            },
        }])
        .unwrap();
    assert!(store.load_tasks().unwrap().is_empty());
    assert_eq!(store.latest_sequence().unwrap(), 12);
}

#[test]
fn media_push_terminal_and_credential_cleanup_commit_together() {
    let mut store = CoreStore::in_memory().unwrap();
    store
        .store_credential("push-credential", "encrypted", "browser_replay")
        .unwrap();
    let request = crate::MediaPushRequest {
        id: "push-atomic".into(),
        push_kind: "cast".into(),
        url: "https://cdn.test/a.mp4".into(),
        title: String::new(),
        status: "pending".into(),
        message: String::new(),
        location: String::new(),
        credential_ref: Some("push-credential".into()),
        mime_type: String::new(),
        created_at_ms: 1,
    };
    store
        .apply_events(&[EventEnvelope {
            sequence: 1,
            event: CoreEvent::MediaPushRequested {
                request: request.clone(),
            },
        }])
        .unwrap();
    assert!(store.load_credential("push-credential").unwrap().is_some());
    store.connection.execute_batch("CREATE TRIGGER abort_checkpoint BEFORE UPDATE ON event_checkpoints BEGIN SELECT RAISE(ABORT, 'injected checkpoint failure'); END;").unwrap();
    let mut resolved = request;
    resolved.status = "done".into();
    let terminal = [EventEnvelope {
        sequence: 2,
        event: CoreEvent::MediaPushResolved { request: resolved },
    }];
    assert!(store.apply_events(&terminal).is_err());
    assert!(store.load_credential("push-credential").unwrap().is_some());
    assert_eq!(store.latest_sequence().unwrap(), 1);
    assert!(store
        .query_handoffs(Some("push-atomic"), None, true)
        .unwrap()[0]
        .contains("pending"));
    store
        .connection
        .execute_batch("DROP TRIGGER abort_checkpoint;")
        .unwrap();
    store.apply_events(&terminal).unwrap();
    assert!(store.load_credential("push-credential").unwrap().is_none());
    assert!(store
        .query_handoffs(Some("push-atomic"), None, true)
        .unwrap()
        .is_empty());
}

#[test]
fn critical_commits_use_full_sync_and_restore_normal_after_rollback() {
    let mut store = CoreStore::in_memory().unwrap();
    store
        .connection
        .execute_batch(
            "CREATE TABLE sync_observations(value INTEGER);\
         CREATE TRIGGER observe_task_sync BEFORE INSERT ON tasks BEGIN \
           INSERT INTO sync_observations SELECT synchronous FROM pragma_synchronous; END;\
         CREATE TRIGGER observe_credential_sync BEFORE INSERT ON credentials BEGIN \
           INSERT INTO sync_observations SELECT synchronous FROM pragma_synchronous; END;",
        )
        .unwrap();
    let snapshot = crate::TaskSnapshot {
        task_id: "durable-task".into(),
        status: "downloading".into(),
        ..Default::default()
    };
    let event = |sequence, event| EventEnvelope { sequence, event };
    store
        .apply_events(&[event(
            1,
            CoreEvent::TaskCreated {
                snapshot: snapshot.clone(),
            },
        )])
        .unwrap();
    store
        .apply_events(&[event(
            2,
            CoreEvent::TaskProgress {
                snapshot: snapshot.clone(),
            },
        )])
        .unwrap();
    store
        .store_credential("durable-secret", "protected", "browser_replay")
        .unwrap();
    let sync_levels: Vec<i64> = store
        .connection
        .prepare("SELECT value FROM sync_observations")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(sync_levels, vec![2, 1, 2]);
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER fail_durable_checkpoint BEFORE UPDATE ON event_checkpoints BEGIN \
         SELECT RAISE(ABORT, 'injected durable commit failure'); END;",
        )
        .unwrap();
    let terminal = crate::TaskSnapshot {
        status: "completed".into(),
        ..snapshot
    };
    let events = [event(3, CoreEvent::TaskProgress { snapshot: terminal })];
    assert!(store.apply_events(&events).is_err());
    assert_eq!(store.latest_sequence().unwrap(), 2);
    assert_eq!(store.load_tasks().unwrap()[0].status, "downloading");
    let restored: i64 = store
        .connection
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .unwrap();
    assert_eq!(restored, 1);
    store
        .connection
        .execute_batch("DROP TRIGGER fail_durable_checkpoint")
        .unwrap();
    store.apply_events(&events).unwrap();
    let final_sync: i64 = store
        .connection
        .query_row(
            "SELECT value FROM sync_observations ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(final_sync, 2);
    assert_eq!(store.load_tasks().unwrap()[0].status, "completed");
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER observe_telemetry_sync BEFORE INSERT ON event_checkpoints BEGIN \
           INSERT INTO sync_observations SELECT synchronous FROM pragma_synchronous; END;",
        )
        .unwrap();
    store
        .apply_events(&[event(
            4,
            CoreEvent::TaskProgress {
                snapshot: crate::TaskSnapshot {
                    task_id: "other-task".into(),
                    status: "downloading".into(),
                    ..Default::default()
                },
            },
        )])
        .unwrap();
    let telemetry_sync: i64 = store
        .connection
        .query_row(
            "SELECT value FROM sync_observations ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(telemetry_sync, 1);
}

// A credential is the only copy of a secret the plaintext of which never
// reaches the database, so the settings write that names it has to share its
// transaction.  The test lives in this module, so it can arm a trigger that
// makes the settings INSERT fail -- the only honest way to reach the
// "second statement fails" shape without a hook in production code.
#[test]
fn a_failed_settings_write_rolls_back_the_credential_delete() {
    let mut store = CoreStore::in_memory().unwrap();
    store
        .store_credential("site:example", "blob", "site_rule")
        .unwrap();
    assert!(store.load_credential("site:example").unwrap().is_some());

    store
        .connection
        .execute_batch(
            "CREATE TRIGGER abort_settings BEFORE INSERT ON settings \
             BEGIN SELECT RAISE(ABORT, 'injected settings failure'); END;",
        )
        .unwrap();
    let broken = BTreeMap::from([("site_rules".to_string(), serde_json::json!([]))]);
    let error = store
        .apply_credential_with_settings(
            Some(CredentialWrite::Delete {
                credential_ref: "site:example",
            }),
            &broken,
        )
        .unwrap_err();
    assert!(!error.is_empty(), "{error}");
    assert!(
        store.load_credential("site:example").unwrap().is_some(),
        "the delete must not survive a settings write that never committed"
    );
    store
        .connection
        .execute("DROP TRIGGER abort_settings", [])
        .unwrap();

    let settings = BTreeMap::from([("site_rules".to_string(), serde_json::json!([]))]);
    store
        .apply_credential_with_settings(
            Some(CredentialWrite::Delete {
                credential_ref: "site:example",
            }),
            &settings,
        )
        .unwrap();
    assert!(store.load_credential("site:example").unwrap().is_none());
    assert_eq!(store.setting_string("site_rules", "MISSING").unwrap(), "[]");
}

// The commitment has to hold in the other direction too: storing a new
// credential must not be visible while the rule that names it is still the
// old one.
#[test]
fn storing_a_credential_lands_with_its_setting() {
    let mut store = CoreStore::in_memory().unwrap();
    let settings = BTreeMap::from([("site_rules".to_string(), serde_json::json!(["a"]))]);
    store
        .apply_credential_with_settings(
            Some(CredentialWrite::Store {
                credential_ref: "site:a",
                protected_blob: "blob",
                kind: "site_rule",
            }),
            &settings,
        )
        .unwrap();
    assert_eq!(
        store.load_credential("site:a").unwrap().as_deref(),
        Some("blob")
    );
    assert_eq!(store.setting_string("site_rules", "").unwrap(), "[\"a\"]");

    // `None` still writes the settings, which is what clearing an
    // already-empty reference legitimately needs.
    store
        .apply_credential_with_settings(
            None,
            &BTreeMap::from([("site_rules".to_string(), serde_json::json!(["b"]))]),
        )
        .unwrap();
    assert_eq!(store.setting_string("site_rules", "").unwrap(), "[\"b\"]");
}

#[test]
fn checkpoint_checks_entire_batch_and_rejects_integer_overflow() {
    let mut store = CoreStore::in_memory().unwrap();
    let events = |sequence| EventEnvelope {
        sequence,
        event: CoreEvent::TaskDeleted {
            task_id: "missing".into(),
        },
    };
    store.apply_events(&[events(9), events(5)]).unwrap();
    assert_eq!(store.latest_sequence().unwrap(), 9);
    assert!(store.apply_events(&[events(u64::MAX)]).is_err());
    assert_eq!(store.latest_sequence().unwrap(), 9);
    assert!(store
        .save_handoff("overflow", "{}", "pending", None, u64::MAX)
        .is_err());
    assert!(store.load_handoffs().unwrap().is_empty());
}

#[test]
fn event_checkpoint_never_regresses_below_reserved_sequence() {
    let mut store = CoreStore::in_memory().unwrap();
    store.reserve_event_sequence(500).unwrap();
    let envelope = EventEnvelope {
        sequence: 12,
        event: CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: "hello".into(),
        },
    };
    store
        .apply_events_spec_and_settings(&[envelope], None, None, None, None)
        .unwrap();
    let checkpoint: i64 = store
        .connection
        .query_row(
            "SELECT sequence FROM event_checkpoints WHERE checkpoint_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        checkpoint, 500,
        "persisting an earlier sequence must not overwrite a higher reserved checkpoint"
    );
}

#[test]
fn ephemeral_telemetry_events_do_not_commit_sqlite_writes() {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-zero-idle-flush-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let database = root.join("data.db");
    let mut core = crate::PersistentCore::open(&database).unwrap();
    let observer = Connection::open(&database).unwrap();
    let data_version = || {
        observer
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let baseline_version = data_version();
    let base_seq = core.latest_sequence();

    let ping_events = core.handle(crate::CoreCommand::Ping).unwrap();
    assert_eq!(ping_events.len(), 1);
    assert!(matches!(ping_events[0].event, CoreEvent::Ready { .. }));
    assert!(!is_durable_event(&ping_events[0].event));
    let hello = core
        .handle(CoreCommand::BrowserHello {
            version: "fixture".into(),
            browser: "edge".into(),
        })
        .unwrap();
    assert!(matches!(
        hello[0].event,
        CoreEvent::BrowserStatus {
            connected: true,
            ..
        }
    ));

    let ephemeral_events = [
        CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: "idle check".into(),
        },
        CoreEvent::ProbeResult {
            url: "https://cdn.example.test/video.mp4".into(),
            resource_kind: crate::ResourceKind::File,
            label: "MP4 Video".into(),
            variants: Vec::new(),
        },
        CoreEvent::TaskLog {
            task_id: "task-1".into(),
            lines: vec!["line 1".into()],
        },
        CoreEvent::UiShow {
            surface: "main".into(),
        },
        CoreEvent::UiReady {
            launch_id: "launch-1".into(),
            surface: "main".into(),
        },
    ];

    let mut expected_seq = base_seq + 1;
    assert_eq!(ping_events[0].sequence, expected_seq);
    expected_seq += 1;
    assert_eq!(hello[0].sequence, expected_seq);
    for event in ephemeral_events {
        assert!(!is_durable_event(&event), "expected non-durable: {event:?}");
        let emitted = core.emit(event).unwrap();
        expected_seq += 1;
        assert_eq!(emitted[0].sequence, expected_seq);
    }

    // Durable state-mutating events remain durable.
    assert!(is_durable_event(&CoreEvent::TaskDeleted {
        task_id: "t1".into()
    }));
    assert!(is_durable_event(&CoreEvent::SettingsChanged {
        keys: vec!["download_dir".into()]
    }));

    // Subscribers still see every monotonic sequence in the runtime ring buffer.
    let batch = core.events_after(base_seq, 32);
    assert_eq!(batch.len(), 7);
    assert_eq!(batch.last().unwrap().sequence, expected_seq);

    // Zero SQLite disk commits occurred during the entire idle/telemetry sequence.
    assert_eq!(
        data_version(),
        baseline_version,
        "idle pings and ephemeral notifications must not write to SQLite"
    );

    drop(observer);
    drop(core);
    let reopened = CoreStore::open(&database).unwrap();
    assert_eq!(reopened.latest_sequence().unwrap(), expected_seq);
    drop(reopened);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn transient_events_do_not_advance_reserved_sequence_and_next_volatile_progress_reserves_checkpoint(
) {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-store-reserved-seq-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_nanos()
    ));
    let database = root.join("data.db");
    let mut core = crate::PersistentCore::open(&database).expect("open core");
    core.handle(crate::CoreCommand::CreateTask {
        spec: TaskSpec {
            url: "https://cdn.example.test/large.bin".into(),
            filename: "large.bin".into(),
            ..Default::default()
        },
    })
    .expect("create task");
    // Put task into downloading so subsequent same-stage UpdateProgress is volatile.
    core.handle(crate::CoreCommand::UpdateProgress {
        task_id: "task-1".into(),
        downloaded_bytes: 100,
        total_bytes: Some(1_000_000),
        speed_bytes_per_sec: 100,
        stage: "transfer".into(),
        status: "downloading".into(),
    })
    .expect("initial downloading transition");

    // Emit enough transient events to exceed any initial checkpoint without touching SQLite.
    for idx in 0..300 {
        core.emit(CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: format!("transient-{idx}"),
        })
        .expect("emit transient toast");
    }
    let seq_before_volatile = core.latest_sequence();
    let observer = CoreStore::open(&database).expect("open observer store");
    let persisted_before = observer
        .latest_sequence()
        .expect("read persisted seq before");
    assert!(
        persisted_before < seq_before_volatile,
        "transient toasts should not advance persisted sequence ({persisted_before} vs {seq_before_volatile})"
    );

    let progress_events = core
        .handle(crate::CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 200,
            total_bytes: Some(1_000_000),
            speed_bytes_per_sec: 200,
            stage: "transfer".into(),
            status: "downloading".into(),
        })
        .expect("volatile progress after transient burst");
    let progress_seq = progress_events[0].sequence;
    let persisted_after = observer
        .latest_sequence()
        .expect("read persisted seq after");
    assert!(
        persisted_after >= progress_seq,
        "volatile progress must reserve SQLite checkpoint >= {progress_seq}, got {persisted_after}"
    );

    drop(observer);
    drop(core);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn gc_orphan_credentials_preserves_settings_young_rows_tasks_pending_handoffs_and_sweeps_aged_orphans(
) {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-cred-gc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_nanos()
    ));
    let database = root.join("data.db");
    let mut store = CoreStore::open(&database).expect("open store");

    #[cfg(windows)]
    {
        let _ = store
            .sanitize_urls(TaskSpec {
                url: "ftp://stamp:secret@stamp.example/file.bin".into(),
                ..Default::default()
            })
            .expect("sanitize ftp url");
        let stamped_ms: i64 = store
            .connection
            .query_row(
                "SELECT created_at_ms FROM credentials WHERE kind = 'url_password' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("query url_password created_at_ms");
        assert!(
            stamped_ms > 1_700_000_000_000,
            "protect_url_password must stamp real epoch ms, got {stamped_ms}"
        );
        store
            .connection
            .execute("DELETE FROM credentials", [])
            .expect("reset initial test credential");
    }

    let insert_aged = |store: &CoreStore, cred_ref: &str, kind: &str, created_at_ms: i64| {
        store
            .connection
            .execute(
                "INSERT OR REPLACE INTO credentials(credential_ref, protected_blob, kind, created_at_ms) VALUES (?1, 'blob', ?2, ?3)",
                params![cred_ref, kind, created_at_ms],
            )
            .expect("insert test credential");
    };

    // 1. Protected system credential refs / kinds (aged).
    insert_aged(
        &store,
        DEFAULT_COOKIE_CREDENTIAL_REF,
        "default_cookie",
        1_000,
    );
    insert_aged(
        &store,
        SUBTITLE_API_KEY_CREDENTIAL_REF,
        "subtitle_api_key",
        1_000,
    );

    // 2. Young orphan credential (must survive min_age_ms = 60_000).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("epoch")
        .as_millis() as i64;
    insert_aged(&store, "cred-young-orphan", "browser_replay", now_ms);

    // 3. Task-referenced credentials + URL/mirror/proxy passwords (aged).
    insert_aged(&store, "cred-task-main", "browser_replay", 1_000);
    insert_aged(&store, "cred-task-replay", "browser_replay", 1_000);
    let task_url = "ftp://alice@task.example/archive.zip";
    let mirror_url = "sftp://bob@mirror.example/archive.zip";
    let proxy_url = "http://puser@proxy.example:8080";
    let task_pw_key = crate::url_credentials::transfer_url_password_key(
        "ftp://alice:pw@task.example/archive.zip",
    )
    .expect("task pw key");
    let mirror_pw_key = crate::url_credentials::transfer_url_password_key(
        "sftp://bob:pw@mirror.example/archive.zip",
    )
    .expect("mirror pw key");
    let proxy_pw_key =
        crate::url_credentials::proxy_password_key("http://puser:pw@proxy.example:8080")
            .expect("proxy pw key");
    insert_aged(&store, &task_pw_key, "url_password", 1_000);
    insert_aged(&store, &mirror_pw_key, "url_password", 1_000);
    insert_aged(&store, &proxy_pw_key, "url_password", 1_000);

    let mut runtime = crate::CoreRuntime::new();
    let task_spec = TaskSpec {
        url: task_url.into(),
        resource_kind: crate::ResourceKind::Ftp,
        filename: "archive.zip".into(),
        credential_ref: Some("cred-task-main".into()),
        replay_context_ref: Some("cred-task-replay".into()),
        mirrors: vec![mirror_url.into()],
        proxy: proxy_url.into(),
        ..Default::default()
    };
    let created_events = runtime.handle(crate::CoreCommand::CreateTask {
        spec: task_spec.clone(),
    });
    store
        .apply_events_and_spec(&created_events, Some(&task_spec))
        .expect("persist task spec");

    // 4. Pending BrowserHandoff & pending MediaPushRequest vs rejected BrowserHandoff.
    insert_aged(&store, "cred-handoff-pending", "browser_replay", 1_000);
    insert_aged(&store, "cred-handoff-replay", "browser_replay", 1_000);
    insert_aged(&store, "cred-handoff-rejected", "browser_replay", 1_000);
    let push_pw_key =
        crate::url_credentials::transfer_url_password_key("ftp://cast:pw@push.example/video.mp4")
            .expect("push pw key");
    insert_aged(&store, &push_pw_key, "url_password", 1_000);

    let pending_handoff = serde_json::json!({
        "id": "h-pending",
        "request_id": "",
        "offer": {
            "url": "https://cdn.example/v.mp4",
            "resource_kind": "file",
            "handoff_id": "h-pending",
            "credential_ref": "cred-handoff-pending",
            "replay_context_ref": "cred-handoff-replay"
        },
        "status": "pending",
        "presentation": "queued",
        "task_id": null,
        "created_at_ms": 1
    })
    .to_string();
    store
        .save_handoff("h-pending", &pending_handoff, "pending", None, 1)
        .expect("save pending handoff");

    let pending_push = serde_json::json!({
        "id": "push-pending",
        "url": "ftp://cast@push.example/video.mp4",
        "title": "Push",
        "status": "pending",
        "created_at_ms": 2
    })
    .to_string();
    store
        .save_handoff("push-pending", &pending_push, "pending", None, 2)
        .expect("save pending media push");

    let rejected_handoff = serde_json::json!({
        "id": "h-rejected",
        "request_id": "",
        "offer": {
            "url": "https://cdn.example/old.mp4",
            "resource_kind": "file",
            "handoff_id": "h-rejected",
            "credential_ref": "cred-handoff-rejected"
        },
        "status": "rejected",
        "presentation": "queued",
        "task_id": null,
        "created_at_ms": 3
    })
    .to_string();
    store
        .save_handoff("h-rejected", &rejected_handoff, "rejected", None, 3)
        .expect("save rejected handoff");

    // 5. Settings: site_rules credential_ref + proxy password + arbitrary setting URL password.
    insert_aged(&store, "cred-site-rule", "site_rule", 1_000);
    let rule_proxy_pw_key =
        crate::url_credentials::proxy_password_key("https://srule:pw@rules.example:443")
            .expect("rule proxy pw key");
    let custom_setting_pw_key =
        crate::url_credentials::transfer_url_password_key("ftp://suser:pw@set.example/item")
            .expect("setting url pw key");
    insert_aged(&store, &rule_proxy_pw_key, "url_password", 1_000);
    insert_aged(&store, &custom_setting_pw_key, "url_password", 1_000);
    let rules_json = serde_json::json!([{
        "host": "rules.example",
        "proxy_mode": "manual",
        "proxy": "https://srule@rules.example:443",
        "credential_ref": "cred-site-rule"
    }])
    .to_string();
    store
        .set_setting("site_rules", serde_json::Value::String(rules_json))
        .expect("save site_rules");
    store
        .set_setting(
            "custom_saved_url",
            serde_json::Value::String("ftp://suser@set.example/item".into()),
        )
        .expect("save custom_saved_url");

    // 6. Aged unreferenced orphan.
    insert_aged(&store, "cred-aged-orphan", "browser_replay", 1_000);

    let swept = store
        .gc_orphan_credentials(60_000)
        .expect("run credential GC");
    assert_eq!(
        swept, 2,
        "only aged unreferenced & rejected-handoff credentials should be swept"
    );

    for gone in ["cred-aged-orphan", "cred-handoff-rejected"] {
        assert!(
            store.load_credential(gone).expect("load gone").is_none(),
            "expected {gone} to be deleted"
        );
    }
    for kept in [
        DEFAULT_COOKIE_CREDENTIAL_REF,
        SUBTITLE_API_KEY_CREDENTIAL_REF,
        "cred-young-orphan",
        "cred-task-main",
        "cred-task-replay",
        task_pw_key.as_str(),
        mirror_pw_key.as_str(),
        proxy_pw_key.as_str(),
        "cred-handoff-pending",
        "cred-handoff-replay",
        push_pw_key.as_str(),
        "cred-site-rule",
        rule_proxy_pw_key.as_str(),
        custom_setting_pw_key.as_str(),
    ] {
        assert!(
            store.load_credential(kept).expect("load kept").is_some(),
            "expected {kept} to be preserved by GC"
        );
    }

    drop(store);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn progress_writer_busy_timeout_and_write_settings_preserves_crawl_and_pending_handoff_proxies() {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-store-g5-1-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_nanos()
    ));
    let db = root.join("core.sqlite3");
    let mut store = CoreStore::open(&db).expect("open store");

    // 1. Verify `open_progress_writer_connection` sets `PRAGMA busy_timeout = 5000`
    // and waits cleanly for a concurrent `IMMEDIATE` transaction instead of `SQLITE_BUSY`.
    let mut runtime = crate::CoreRuntime::new();
    let spec = TaskSpec {
        url: "https://example.test/sample.bin".into(),
        filename: "sample.bin".into(),
        ..Default::default()
    };
    let created = runtime.handle(crate::CoreCommand::CreateTask { spec: spec.clone() });
    store
        .apply_events_and_spec(&created, Some(&spec))
        .expect("create sample task");
    let snapshot = store.load_tasks().expect("load tasks").remove(0);

    let mut writer = store
        .open_progress_writer_connection()
        .expect("open progress writer connection");
    let timeout_ms: i64 = writer
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("query busy_timeout");
    assert_eq!(timeout_ms, 5000);

    let blocker = Connection::open(&db).expect("open blocker");
    blocker
        .execute_batch("BEGIN IMMEDIATE")
        .expect("begin immediate lock");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        blocker.execute_batch("COMMIT").expect("commit blocker");
    });
    let mut updated_snapshot = snapshot;
    updated_snapshot.downloaded_bytes = 777;
    let written = write_progress_rows(
        &mut writer,
        &[ProgressRow {
            snapshot: updated_snapshot,
            sequence: 99,
        }],
    )
    .expect("progress writer must wait on busy_timeout instead of failing");
    assert_eq!(written, 1);
    releaser.join().expect("join releaser");
    drop(writer);

    // 2. Verify `write_settings` preserves proxy `url_password` credentials referenced by
    // `crawl_projects`, pending `handoffs`, and remaining `settings`, while removing true orphans.
    let crawl_proxy_full = "http://cuser:crawl-secret@crawl-proxy.example:8080";
    let crawl_proxy_redacted = "http://cuser@crawl-proxy.example:8080";
    let handoff_proxy_full = "http://huser:handoff-secret@handoff-proxy.example:8080";
    let handoff_proxy_redacted = "http://huser@handoff-proxy.example:8080";
    let setting_proxy_full = "socks5://suser:setting-secret@setting-proxy.example:1080";
    let setting_proxy_redacted = "socks5://suser@setting-proxy.example:1080";
    let orphan_proxy_full = "http://ouser:orphan-secret@orphan-proxy.example:8080";
    let orphan_proxy_redacted = "http://ouser@orphan-proxy.example:8080";

    let initial_rules = serde_json::json!([
        { "host": "h.example", "proxy_mode": "manual", "proxy": handoff_proxy_full },
        { "host": "s.example", "proxy_mode": "manual", "proxy": setting_proxy_full },
        { "host": "o.example", "proxy_mode": "manual", "proxy": orphan_proxy_full }
    ])
    .to_string();
    store
        .set_settings(&BTreeMap::from([
            ("proxy_url".into(), serde_json::json!(crawl_proxy_full)),
            ("site_rules".into(), serde_json::json!(initial_rules)),
            (
                "custom_aux_proxy".into(),
                serde_json::json!(setting_proxy_redacted),
            ),
        ]))
        .expect("store initial proxy settings");

    let crawl_state_json = serde_json::json!({
        "project": { "id": "crawl-1", "status": "paused" },
        "proxy": crawl_proxy_redacted
    })
    .to_string();
    store
        .connection
        .execute(
            "INSERT INTO crawl_projects(project_id, state_json) VALUES ('crawl-1', ?1)",
            params![crawl_state_json],
        )
        .expect("insert crawl project");

    let pending_handoff_json = serde_json::json!({
        "id": "handoff-keep",
        "status": "pending",
        "offer": {
            "url": "https://h.example/file.bin",
            "proxy": handoff_proxy_redacted
        }
    })
    .to_string();
    store
        .save_handoff("handoff-keep", &pending_handoff_json, "pending", None, 10)
        .expect("save pending handoff");

    let rejected_handoff_json = serde_json::json!({
        "id": "handoff-drop",
        "status": "rejected",
        "offer": {
            "url": "https://o.example/file.bin",
            "proxy": orphan_proxy_redacted
        }
    })
    .to_string();
    store
        .save_handoff("handoff-drop", &rejected_handoff_json, "rejected", None, 11)
        .expect("save rejected handoff");

    // Clear global proxy_url and site_rules.
    store
        .set_settings(&BTreeMap::from([
            ("proxy_url".into(), serde_json::json!("")),
            ("site_rules".into(), serde_json::json!("[]")),
        ]))
        .expect("clear global proxy_url and site_rules");

    assert_eq!(
        store
            .hydrate_proxy(crawl_proxy_redacted)
            .expect("hydrate crawl"),
        crawl_proxy_full,
        "active/paused crawl project proxy password must survive global proxy_url change"
    );
    assert_eq!(
        store
            .hydrate_proxy(handoff_proxy_redacted)
            .expect("hydrate pending handoff"),
        handoff_proxy_full,
        "pending handoff proxy password must survive site_rules change"
    );
    assert_eq!(
        store
            .hydrate_proxy(setting_proxy_redacted)
            .expect("hydrate remaining setting"),
        setting_proxy_full,
        "remaining settings proxy password must survive site_rules change"
    );
    assert_eq!(
        store
            .hydrate_proxy(orphan_proxy_redacted)
            .expect("hydrate orphan"),
        orphan_proxy_redacted,
        "unreferenced / rejected-handoff proxy password must still be deleted"
    );

    drop(store);
    let _ = fs::remove_dir_all(root);
}
