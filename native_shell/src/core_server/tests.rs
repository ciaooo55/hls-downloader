use super::*;
use crate::{CoreIpcClient, ResourceKind, ResourceOffer, TaskSpec};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::TcpListener;

#[test]
fn in_memory_core_does_not_bootstrap_from_disk() {
    let server = CoreServer::in_memory().unwrap();
    let core = server.coordinator().core();
    let persisted_version = core
        .lock()
        .unwrap()
        .store()
        .setting_string("legal_terms_version", "")
        .unwrap();
    assert!(
        persisted_version.is_empty(),
        "in_memory Core must not import config.json or persist bootstrap rows"
    );
    assert!(server.coordinator().settings().unwrap().legal_accepted);
    server.shutdown();
}

#[test]
fn product_bootstrap_removes_the_obsolete_first_run_legal_blocker() {
    let coordinator = CoreCoordinator::new(PersistentCore::in_memory().unwrap());
    bootstrap_store(&coordinator).unwrap();
    let seq_after_first = coordinator.lock().unwrap().latest_sequence();
    assert!(seq_after_first >= 1);
    // Second cold-start bootstrap with up-to-date settings must skip redundant SQLite writes.
    bootstrap_store(&coordinator).unwrap();
    let seq_after_second = coordinator.lock().unwrap().latest_sequence();
    assert_eq!(
        seq_after_first, seq_after_second,
        "warm-start bootstrap_store must not re-write unchanged legal settings"
    );
    let core = coordinator.core();
    let core = core.lock().unwrap();
    assert!(core
        .store()
        .setting_bool("legal_terms_accepted", false)
        .unwrap());
    assert_eq!(
        core.store()
            .setting_string("legal_terms_version", "")
            .unwrap(),
        crate::LEGAL_TERMS_VERSION
    );

    // The packaged first-run database must be equivalent to normal bootstrap.
    let root = std::env::temp_dir().join(format!("hls-bootstrap-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("data.db");
    crate::store::seed_server_database(&path).unwrap();
    let seeded = CoreCoordinator::new(PersistentCore::open(&path).unwrap());
    assert_eq!(seeded.latest_sequence().unwrap(), seq_after_first);
    bootstrap_store(&seeded).unwrap();
    assert_eq!(
        seeded.latest_sequence().unwrap(),
        seq_after_first,
        "first launch should not require a second settings commit"
    );
    drop(seeded);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shutdown_command_stops_the_core_after_acknowledging() {
    let server = CoreServer::in_memory().unwrap();
    let response = (server.handler())(CorePipeRequest::Command {
        request_id: 7,
        command: CoreCommand::Shutdown,
    });
    assert!(matches!(
        response,
        CorePipeResponse::Events { request_id: 7, .. }
    ));
    assert!(server.stop_handle().load(Ordering::SeqCst));
}

#[test]
fn capabilities_publish_the_v7_command_and_setting_contract() {
    let server = CoreServer::in_memory().unwrap();
    let response = (server.handler())(CorePipeRequest::Capabilities { request_id: 91 });
    match response {
        CorePipeResponse::Capabilities {
            request_id,
            product_version,
            protocol_version,
            commands,
            settings,
            max_frame_bytes,
        } => {
            assert_eq!(request_id, 91);
            assert_eq!(product_version, env!("CARGO_PKG_VERSION"));
            assert_eq!(protocol_version, V7_PROTOCOL_VERSION);
            assert!(commands.contains(&"probe_url".to_string()));
            assert!(commands.contains(&"discover_cast_devices".to_string()));
            assert!(commands.contains(&"import_paths".to_string()));
            assert!(commands.contains(&"set_default_cookie".to_string()));
            assert!(commands.contains(&"export_tasks".to_string()));
            assert!(settings.contains(&"browser_takeover_enabled".to_string()));
            assert!(settings.contains(&"reduce_motion".to_string()));
            assert!(settings.contains(&"temp_dir".to_string()));
            assert_eq!(max_frame_bytes, crate::core_ipc::V7_PIPE_MAX_FRAME as u64);
        }
        other => panic!("unexpected capabilities response: {other:?}"),
    }
    server.shutdown();
}

#[test]
fn notification_and_remux_settings_round_trip_together() {
    let server = CoreServer::in_memory().unwrap();
    let initial = (server.handler())(CorePipeRequest::LoadSettings { request_id: 90 });
    assert!(matches!(
        initial,
        CorePipeResponse::Settings {
            hls_remux_ts_to_mp4: true,
            ..
        }
    ));
    let disabled = (server.handler())(CorePipeRequest::StoreSettings {
        request_id: 91,
        values: BTreeMap::from([
            ("hls_remux_ts_to_mp4".into(), Value::Bool(false)),
            ("open_folder_on_complete".into(), Value::Bool(true)),
        ]),
    });
    assert!(matches!(
        disabled,
        CorePipeResponse::Settings {
            hls_remux_ts_to_mp4: false,
            ..
        }
    ));
    let reenabled = (server.handler())(CorePipeRequest::StoreSettings {
        request_id: 92,
        values: BTreeMap::from([("hls_remux_ts_to_mp4".into(), Value::Bool(true))]),
    });
    assert!(matches!(
        reenabled,
        CorePipeResponse::Settings {
            hls_remux_ts_to_mp4: true,
            ..
        }
    ));
    let loaded = (server.handler())(CorePipeRequest::LoadSettings { request_id: 93 });
    assert!(matches!(
        loaded,
        CorePipeResponse::Settings {
            open_folder_on_complete: true,
            hls_remux_ts_to_mp4: true,
            ..
        }
    ));
    server.shutdown();
}

#[test]
fn cold_start_ui_events_wake_presenter_and_replay_on_first_wait_events() {
    let _ = crate::power_action::cancel();
    let server = CoreServer::in_memory().unwrap();
    let wakes = Arc::new(Mutex::new(Vec::new()));
    let wakes_clone = Arc::clone(&wakes);
    server.set_presenter_waker(Some(Arc::new(move |mode| {
        wakes_clone.lock().unwrap().push(mode);
    })));

    // 1. ClipboardOffer when no Presenter subscriber is attached:
    deliver_clipboard_offer(
        server.coordinator(),
        &server.presenter_bridge,
        vec!["https://cdn.test/clip.mp4".into()],
    );
    // 2. Cold-start tray NewDownload queued before workbench attaches:
    server.queue_ui_show("new_download");
    // 3. PowerActionPending scheduled when no Presenter subscriber is attached:
    crate::power_action::schedule_with_title("shutdown", "movie.mp4", 30, || true).unwrap();
    server.presenter_bridge.mark_power_action_pending();
    server
        .presenter_bridge
        .wake(PresenterWakeMode::BackgroundToast);

    assert_eq!(
        *wakes.lock().unwrap(),
        vec![
            PresenterWakeMode::BackgroundToast,
            PresenterWakeMode::BackgroundToast
        ]
    );

    // Simulate Presenter booting, reading snapshot_state(), and entering WaitEvents:
    let baseline = server.coordinator().latest_sequence().unwrap();
    let response = (server.handler())(CorePipeRequest::WaitEvents {
        request_id: 55,
        after_sequence: baseline,
        timeout_ms: 50,
    });
    let events = match response {
        CorePipeResponse::Events { events, .. } => events,
        other => panic!("unexpected WaitEvents response: {other:?}"),
    };
    assert!(events.iter().any(|e| matches!(
        &e.event,
        CoreEvent::PowerActionPending { action, title, .. }
            if action == "shutdown" && title == "movie.mp4"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.event,
        CoreEvent::ClipboardOffer { urls }
            if urls == &vec!["https://cdn.test/clip.mp4".to_string()]
    )));
    assert!(events.iter().any(|e| matches!(
        &e.event,
        CoreEvent::UiShow { surface } if surface == "new_download"
    )));

    let _ = crate::power_action::cancel();
    server.shutdown();
}

#[test]
fn theme_settings_validate_and_preserve_explicit_system() {
    let server = CoreServer::in_memory().unwrap();
    let handler = server.handler();
    let mode = |response| match response {
        CorePipeResponse::Settings { theme_mode, .. } => theme_mode,
        other => panic!("unexpected settings response: {other:?}"),
    };
    assert_eq!(
        mode(handler(CorePipeRequest::LoadSettings { request_id: 1 })),
        "system"
    );
    for (index, (key, value, expected)) in [
        ("theme_mode", Value::String("light".into()), "light"),
        ("theme_mode", Value::String("dark".into()), "dark"),
        ("theme_mode", Value::String("system".into()), "system"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            mode(handler(CorePipeRequest::StoreSetting {
                request_id: index as u64 + 2,
                key: key.into(),
                value,
            })),
            expected
        );
    }
    for value in [
        Value::String("invalid".into()),
        Value::Bool(false),
        Value::Null,
    ] {
        assert!(matches!(
            handler(CorePipeRequest::StoreSetting {
                request_id: 20,
                key: "theme_mode".into(),
                value,
            }),
            CorePipeResponse::Error { .. }
        ));
    }
    assert_eq!(
        mode(handler(CorePipeRequest::LoadSettings { request_id: 21 })),
        "system"
    );
    server.shutdown();
}

#[test]
fn proxy_settings_responses_and_events_are_passwordless() {
    let server = CoreServer::in_memory().unwrap();
    let handler = server.handler();
    for (raw, clean) in [
        (
            "http://alice:secret@proxy.example:8080",
            "http://alice@proxy.example:8080",
        ),
        (
            "socks5://bob:pw@127.0.0.1:1080",
            "socks5://bob@127.0.0.1:1080",
        ),
    ] {
        let rules = serde_json::json!([{"host":"media.example","proxy_mode":"manual","proxy":"https://rule:rule-password@rules.example:443"}]);
        let written = handler(CorePipeRequest::StoreSettings {
            request_id: 1,
            values: BTreeMap::from([
                ("proxy_mode".into(), Value::String("manual".into())),
                ("proxy_url".into(), Value::String(raw.into())),
                ("site_rules".into(), Value::String(rules.to_string())),
            ]),
        });
        for response in [
            written,
            handler(CorePipeRequest::LoadSettings { request_id: 2 }),
        ] {
            let CorePipeResponse::Settings {
                proxy_url,
                site_rules,
                ..
            } = response
            else {
                panic!("expected settings");
            };
            assert_eq!(proxy_url, clean);
            assert_eq!(
                crate::parse_site_rules(&site_rules)[0].proxy,
                "https://rule@rules.example:443"
            );
        }
        for (target, expected) in [
            ("https://other.example/file", raw),
            (
                "https://media.example/file",
                "https://rule:rule-password@rules.example:443",
            ),
        ] {
            let spec = server
                .coordinator
                .apply_defaults_to_spec(crate::TaskSpec {
                    url: target.into(),
                    ..Default::default()
                })
                .unwrap();
            let (transfer, _) =
                crate::download_worker::hydrate_replay_headers(&server.coordinator.core(), spec)
                    .unwrap();
            assert_eq!(transfer.proxy, expected);
        }
        let core = server.coordinator.lock().unwrap();
        assert_eq!(core.store().setting_string("proxy_url", "").unwrap(), clean);
        let events = serde_json::to_string(&core.events_after(0, 100)).unwrap();
        assert!(!events.contains(raw) && !events.contains("rule-password"));
    }
    server.shutdown();
}

#[test]
fn invalid_batch_setting_does_not_partially_commit() {
    let server = CoreServer::in_memory().unwrap();
    let response = (server.handler())(CorePipeRequest::StoreSettings {
        request_id: 92,
        values: BTreeMap::from([
            ("theme_mode".to_string(), Value::String("dark".into())),
            ("proxy_mode".to_string(), Value::String("invalid".into())),
        ]),
    });
    assert!(matches!(
        &response,
        CorePipeResponse::Error {
            request_id: Some(92),
            ref code,
            ..
        } if code == "settings_failed"
    ));
    let settings = (server.handler())(CorePipeRequest::LoadSettings { request_id: 93 });
    match settings {
        CorePipeResponse::Settings {
            theme_mode,
            proxy_mode,
            ..
        } => {
            assert_eq!(
                theme_mode, "system",
                "the valid first item must roll back with the batch"
            );
            assert_eq!(proxy_mode, "system");
        }
        other => panic!("unexpected settings response: {other:?}"),
    }
    server.shutdown();
}

#[cfg(windows)]
#[test]
fn default_cookie_is_write_only_over_the_ui_protocol() {
    let server = CoreServer::in_memory().unwrap();
    let response = (server.handler())(CorePipeRequest::SetDefaultCookie {
        request_id: 96,
        cookie: "session=private".into(),
    });
    assert!(matches!(
        &response,
        CorePipeResponse::Settings {
            request_id: 96,
            default_cookie_configured: true,
            ..
        }
    ));
    let encoded = serde_json::to_string(&response).unwrap();
    assert!(!encoded.contains("session=private"));
    assert!(!encoded.contains("dpapi:"));
    server.shutdown();
}

#[test]
fn snapshot_exposes_the_latest_event_sequence() {
    let server = CoreServer::in_memory().unwrap();
    server
        .coordinator()
        .set_setting("legal_terms_accepted", Value::Bool(true))
        .unwrap();
    let create = (server.handler())(CorePipeRequest::Command {
        request_id: 94,
        command: CoreCommand::CreateTask {
            spec: TaskSpec {
                url: "https://example.test/sequence.bin".into(),
                resource_kind: ResourceKind::File,
                filename: "sequence.bin".into(),
                ..Default::default()
            },
        },
    });
    assert!(matches!(
        create,
        CorePipeResponse::Events { request_id: 94, .. }
    ));
    let snapshot = (server.handler())(CorePipeRequest::Snapshot { request_id: 95 });
    match snapshot {
        CorePipeResponse::Snapshot {
            request_id,
            tasks,
            latest_sequence,
            browser_connected,
        } => {
            assert_eq!(request_id, 95);
            assert_eq!(tasks.len(), 1);
            assert!(latest_sequence > 0);
            assert!(!browser_connected);
        }
        other => panic!("unexpected snapshot response: {other:?}"),
    }
    (server.handler())(CorePipeRequest::Command {
        request_id: 96,
        command: CoreCommand::BrowserHello {
            version: "7.0.3".into(),
            browser: "Firefox".into(),
        },
    });
    assert!(matches!(
        (server.handler())(CorePipeRequest::Snapshot { request_id: 97 }),
        CorePipeResponse::Snapshot {
            browser_connected: true,
            ..
        }
    ));
    server.shutdown();
}

#[test]
fn credential_delete_roundtrips_over_ipc() {
    let server = CoreServer::in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut client = CoreIpcClient::connect_addr(addr).unwrap();
    client
        .store_credential("rollback-test", "protected", "browser_replay")
        .unwrap();
    assert_eq!(
        client.load_credential("rollback-test").unwrap().as_deref(),
        Some("protected")
    );
    client.delete_credential("rollback-test").unwrap();
    assert_eq!(client.load_credential("rollback-test").unwrap(), None);
    server.shutdown();
}

#[test]
fn handoff_admission_ipc_retry_returns_same_receipt_and_one_task() {
    let server = CoreServer::in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut first = CoreIpcClient::connect_addr(addr).unwrap();
    let mut retry = CoreIpcClient::connect_addr(addr).unwrap();
    let admission = |id: &str| {
        CorePipeRequest::AdmitHandoff {
        request_id: 1,
        handoff_json: serde_json::json!({
            "id": id, "request_id": "same-request",
            "offer": ResourceOffer { handoff_id: id.into(), url: "https://cdn.test/setup.exe".into(), ..Default::default() },
            "filename": "setup.exe", "title": "", "mime_type": "", "size": 0,
            "status": "pending", "presentation": "queued", "task_id": null, "created_at_ms": 1
        }).to_string(),
    }
    };
    let original = first.request(&admission("first")).unwrap();
    assert_eq!(retry.request(&admission("duplicate")).unwrap(), original);
    assert_eq!(first.load_handoffs().unwrap().len(), 1);
    // Exercise the runtime half as well as the durable row without starting
    // network transfer: direct Core acceptance creates one task only.
    server
        .coordinator()
        .lock()
        .unwrap()
        .handle(CoreCommand::AcceptHandoff {
            handoff_id: "first".into(),
            filename: "setup.exe".into(),
            download_dir: String::new(),
            allow_duplicate: false,
            trusted_ui: true,
            start_paused: false,
            queue_id: String::new(),
            spec_override: None,
        })
        .unwrap();
    let receipt = retry.request(&admission("late")).unwrap();
    match receipt {
        CorePipeResponse::Handoffs { items, .. } => {
            let row: Value = serde_json::from_str(&items[0]).unwrap();
            assert_eq!(row["id"], "first");
            assert_eq!(row["status"], "accepted");
        }
        other => panic!("unexpected admission receipt: {other:?}"),
    }
    assert_eq!(retry.snapshot().unwrap().len(), 1);
    server.shutdown();
}

#[test]
fn ui_and_native_host_share_one_core_over_ipc() {
    let server = CoreServer::in_memory().unwrap();
    server
        .coordinator()
        .set_setting("legal_terms_accepted", Value::Bool(true))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut ui = CoreIpcClient::connect_addr(addr).unwrap();
    let mut host = CoreIpcClient::connect_addr(addr).unwrap();
    ui.command(CoreCommand::CreateTask {
        spec: TaskSpec {
            url: "https://example.test/shared.bin".into(),
            resource_kind: ResourceKind::File,
            filename: "shared.bin".into(),
            ..Default::default()
        },
    })
    .unwrap();
    let tasks = host.snapshot().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].filename, "shared.bin");
    host.store_setting("browser_takeover_enabled", Value::Bool(false))
        .unwrap();
    match ui.load_settings().unwrap() {
        CorePipeResponse::Settings {
            takeover_enabled, ..
        } => assert!(!takeover_enabled),
        other => panic!("{other:?}"),
    }
    server.shutdown();
}

#[test]
fn ui_accept_handoff_is_visible_to_native_host_over_ipc() {
    let server = CoreServer::in_memory().unwrap();
    server
        .coordinator()
        .set_setting("legal_terms_accepted", Value::Bool(true))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut ui = CoreIpcClient::connect_addr(addr).unwrap();
    let mut host = CoreIpcClient::connect_addr(addr).unwrap();
    let offer = ResourceOffer {
        url: "https://cdn.test/setup.exe".into(),
        handoff_id: "handoff-ipc".into(),
        filename: "setup.exe".into(),
        title: "Setup".into(),
        size: 2048,
        ..Default::default()
    };
    let encoded = serde_json::json!({
        "id": "handoff-ipc",
        "offer": offer,
        "filename": "setup.exe",
        "title": "Setup",
        "mime_type": "",
        "size": 2048,
        "status": "pending",
        "presentation": "queued",
        "task_id": null,
        "created_at_ms": 1,
        "request_id": ""
    })
    .to_string();
    host.save_handoff("handoff-ipc", &encoded, "pending", None, 1)
        .unwrap();
    host.command(CoreCommand::OfferResource { offer }).unwrap();
    ui.command(CoreCommand::AcceptHandoff {
        handoff_id: "handoff-ipc".into(),
        filename: "setup.exe".into(),
        download_dir: String::new(),
        allow_duplicate: false,
        trusted_ui: true,
        start_paused: false,
        queue_id: String::new(),
        spec_override: None,
    })
    .unwrap();
    let rows = host.load_handoffs().unwrap();
    assert!(
        rows.iter()
            .any(|row| row.contains("\"status\":\"accepted\"")
                && row.contains("\"task_id\":\"task-")),
        "native host must observe the UI accept: {rows:?}"
    );
    let tasks = host.snapshot().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].filename, "setup.exe");
    server.shutdown();
}

#[test]
fn ui_present_handoff_failure_is_visible_to_native_host_over_ipc() {
    let server = CoreServer::in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut ui = CoreIpcClient::connect_addr(addr).unwrap();
    let mut host = CoreIpcClient::connect_addr(addr).unwrap();
    let offer = ResourceOffer {
        url: "https://cdn.test/clip.bin".into(),
        handoff_id: "handoff-present".into(),
        filename: "clip.bin".into(),
        ..Default::default()
    };
    let encoded = serde_json::json!({
        "id": "handoff-present",
        "offer": offer,
        "filename": "clip.bin",
        "title": "",
        "mime_type": "",
        "size": 1,
        "status": "pending",
        "presentation": "queued",
        "task_id": null,
        "created_at_ms": 1,
        "request_id": ""
    })
    .to_string();
    host.save_handoff("handoff-present", &encoded, "pending", None, 1)
        .unwrap();
    host.command(CoreCommand::OfferResource { offer }).unwrap();
    ui.command(CoreCommand::PresentHandoff {
        handoff_id: "handoff-present".into(),
        ok: false,
        presenter_id: String::new(),
    })
    .unwrap();
    let rows = host.load_handoffs().unwrap();
    assert!(
        rows.iter().any(|row| {
            row.contains("\"presentation\":\"fallback\"") && row.contains("\"status\":\"pending\"")
        }),
        "native host must observe a fallback presentation that remains recoverable: {rows:?}"
    );
    server.shutdown();
}

#[test]
fn present_handoff_roundtrip_p95_under_100ms() {
    let server = CoreServer::in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut ui = CoreIpcClient::connect_addr(addr).unwrap();
    let mut host = CoreIpcClient::connect_addr(addr).unwrap();
    let offer = ResourceOffer {
        url: "https://cdn.test/p95.bin".into(),
        handoff_id: "handoff-p95".into(),
        filename: "p95.bin".into(),
        ..Default::default()
    };
    let encoded = serde_json::json!({
        "id": "handoff-p95",
        "offer": offer,
        "filename": "p95.bin",
        "title": "",
        "mime_type": "",
        "size": 1,
        "status": "pending",
        "presentation": "queued",
        "task_id": null,
        "created_at_ms": 1,
        "request_id": ""
    })
    .to_string();
    host.save_handoff("handoff-p95", &encoded, "pending", None, 1)
        .unwrap();
    host.command(CoreCommand::OfferResource { offer }).unwrap();
    for _ in 0..3 {
        ui.command(CoreCommand::PresentHandoff {
            handoff_id: "handoff-p95".into(),
            ok: true,
            presenter_id: "presenter-p95".into(),
        })
        .unwrap();
    }
    let mut samples = Vec::new();
    for _ in 0..20 {
        let started = std::time::Instant::now();
        ui.command(CoreCommand::PresentHandoff {
            handoff_id: "handoff-p95".into(),
            ok: true,
            presenter_id: "presenter-p95".into(),
        })
        .unwrap();
        samples.push(started.elapsed());
    }
    assert!(
        samples
            .iter()
            .all(|sample| *sample < Duration::from_millis(100)),
        "confirm IPC must stay under 100ms when Core is already running; samples={samples:?}"
    );
    server.shutdown();
}

#[test]
fn warm_core_ipc_command_p95_stays_under_75ms() {
    let server = CoreServer::in_memory().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let mut client = CoreIpcClient::connect_addr(addr).unwrap();
    for _ in 0..5 {
        client.command(CoreCommand::Ping).unwrap();
    }
    let mut samples = (0..64)
        .map(|_| {
            let started = std::time::Instant::now();
            client.command(CoreCommand::Ping).unwrap();
            started.elapsed()
        })
        .collect::<Vec<_>>();
    samples.sort_unstable();
    let p95 = samples[samples.len() * 95 / 100];
    println!("warm_core_ipc_p95_ms={:.3}", p95.as_secs_f64() * 1000.0);
    assert!(
        p95 <= Duration::from_millis(75),
        "warm Core IPC P95 exceeded 75ms: {p95:?}; samples={samples:?}"
    );
    server.shutdown();
}

#[cfg(windows)]
#[test]
fn named_pipe_is_the_product_ipc() {
    let server = CoreServer::in_memory().unwrap();
    server
        .coordinator()
        .set_setting("legal_terms_accepted", Value::Bool(true))
        .unwrap();
    let name = format!(
        r"\\.\pipe\HLSDownloader.v7.t{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let stop = server.stop_handle();
    let handler = server.handler();
    let serve_name = name.clone();
    thread::spawn(move || {
        let _ = crate::NamedPipeServer::new(serve_name).serve_loop(stop, handler);
    });
    let mut ui = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if let Ok(client) = CoreIpcClient::connect_pipe(&name) {
            ui = Some(client);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut ui = ui.expect("named pipe server should accept the UI client");
    let mut host = CoreIpcClient::connect_pipe(&name).unwrap();
    ui.command(CoreCommand::CreateTask {
        spec: TaskSpec {
            url: "https://example.test/pipe.bin".into(),
            resource_kind: ResourceKind::File,
            filename: "pipe.bin".into(),
            ..Default::default()
        },
    })
    .unwrap();
    let tasks = host.snapshot().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].filename, "pipe.bin");
    server.shutdown();
}

#[test]
fn capabilities_lists_task_inspection_and_thumbnail_commands() {
    let server = CoreServer::in_memory().unwrap();
    let handler = server.handler();
    match handler(CorePipeRequest::Capabilities { request_id: 7 }) {
        CorePipeResponse::Capabilities { commands, .. } => {
            for expected in [
                "get_task",
                "get_task_log",
                "refresh_task_request",
                "player_thumbnail",
            ] {
                assert!(
                    commands.iter().any(|cmd| cmd == expected),
                    "Capabilities missing command {expected}: {commands:?}"
                );
            }
        }
        other => panic!("expected Capabilities response, got {other:?}"),
    }
}

#[test]
fn shutdown_emits_shutdown_event_to_connected_subscribers_and_tracks_count() {
    let server = CoreServer::in_memory().unwrap();
    assert!(!server.has_event_subscribers());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);

    let mut subscriber = CoreIpcClient::connect_addr(addr).unwrap();
    let seq = server.coordinator().latest_sequence().unwrap();
    let sub_thread = thread::spawn(move || {
        subscriber.request(&CorePipeRequest::WaitEventBatch {
            request_id: 1,
            after_sequence: seq,
            timeout_ms: 5_000,
        })
    });

    // Wait until the subscriber enters wait_events.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !server.has_event_subscribers() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(server.has_event_subscribers());

    // Emit direct UiShow while subscriber is connected, then verify Shutdown delivery.
    let mut controller = CoreIpcClient::connect_addr(addr).unwrap();
    let shutdown_events = controller.command(CoreCommand::Shutdown).unwrap();
    assert!(shutdown_events
        .iter()
        .any(|env| matches!(env.event, CoreEvent::Shutdown)));

    let response = sub_thread.join().unwrap().unwrap();
    match response {
        CorePipeResponse::EventBatch { batch, .. } => {
            assert!(
                batch
                    .events
                    .iter()
                    .any(|env| matches!(env.event, CoreEvent::Shutdown)),
                "connected subscriber must receive CoreEvent::Shutdown before IPC closes: {batch:?}"
            );
        }
        other => panic!("expected EventBatch, got {other:?}"),
    }
    assert!(worker.join().unwrap().is_ok());
    assert!(!server.has_event_subscribers());
}

#[cfg(windows)]
#[test]
fn shutdown_wakes_blocked_named_pipe_listener_via_stop_handle() {
    let server = CoreServer::in_memory().unwrap();
    let pipe_name = format!(
        r"\\.\pipe\HLSDownloader.v7.stoptest.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let worker = server.start_named_pipe_listener(pipe_name.clone()).unwrap();

    let mut client = crate::NamedPipeClient::connect(&pipe_name, 2_000).unwrap();
    let events = client
        .request(&CorePipeRequest::Command {
            request_id: 1,
            command: CoreCommand::Ping,
        })
        .unwrap();
    assert!(matches!(events, CorePipeResponse::Events { .. }));
    drop(client);

    let started = std::time::Instant::now();
    server.shutdown();
    let joined = worker.join().expect("named pipe listener should not panic");
    assert!(
        joined.is_ok(),
        "named pipe listener returned error: {joined:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "NamedPipeStopHandle should wake ConnectNamedPipe promptly, took {:?}",
        started.elapsed()
    );
}

#[test]
fn get_task_is_read_only_and_preserves_sequence_and_sqlite_data_version() {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-get-task-readonly-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_nanos()
    ));
    let database = root.join("data.db");
    let server = CoreServer::open_path(&database).expect("open server");
    server
        .coordinator()
        .set_setting("legal_terms_accepted", Value::Bool(true))
        .expect("accept legal");
    server
        .coordinator()
        .dispatch(CoreCommand::CreateTask {
            spec: TaskSpec {
                url: "https://cdn.example.test/read-only.bin".into(),
                filename: "read-only.bin".into(),
                start_paused: true,
                ..Default::default()
            },
        })
        .expect("create paused task");

    let observer = rusqlite::Connection::open(&database).expect("open observer");
    let data_version = || {
        observer
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .expect("read data_version")
    };
    let base_seq = server.coordinator().latest_sequence().expect("base seq");
    let base_ver = data_version();

    let found = server
        .coordinator()
        .dispatch(CoreCommand::GetTask {
            task_id: "task-1".into(),
        })
        .expect("GetTask existing");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].sequence, base_seq);
    assert!(matches!(found[0].event, CoreEvent::TaskUpdated { .. }));

    let missing = server
        .coordinator()
        .dispatch(CoreCommand::GetTask {
            task_id: "sftp://alice:secret@example.test/missing".into(),
        })
        .expect("GetTask missing");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].sequence, base_seq);
    match &missing[0].event {
        CoreEvent::Error { code, message } => {
            assert_eq!(code, "task_not_found");
            assert!(!message.contains("secret"));
        }
        other => panic!("expected task_not_found error, got {other:?}"),
    }

    assert_eq!(
        server.coordinator().latest_sequence().expect("after seq"),
        base_seq,
        "GetTask must not advance runtime sequence"
    );
    assert_eq!(data_version(), base_ver, "GetTask must not write to SQLite");
    drop(observer);
    server.shutdown_and_flush();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn non_ui_wait_event_batch_does_not_suppress_ui_wake_or_steal_install_result() {
    let server = CoreServer::in_memory().expect("in_memory server");
    let woke_modes = Arc::new(Mutex::new(Vec::new()));
    {
        let woke_modes = Arc::clone(&woke_modes);
        server.set_presenter_waker(Some(Arc::new(move |mode| {
            if let Ok(mut list) = woke_modes.lock() {
                list.push(mode);
            }
        })));
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    let worker = server.serve(listener);

    let mut host_sub = CoreIpcClient::connect_addr(addr).expect("connect host subscriber");
    let seq = server.coordinator().latest_sequence().expect("initial seq");
    let host_wait = thread::spawn(move || {
        host_sub.request(&CorePipeRequest::WaitEventBatch {
            request_id: 1,
            after_sequence: seq,
            timeout_ms: 400,
        })
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !server.has_event_subscribers() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(server.has_event_subscribers());
    assert!(
        !server.has_ui_subscribers(),
        "WaitEventBatch must not register as a UI subscriber"
    );

    server.queue_install_result(hls_client::update_install::InstallResult {
        version: "10.1.0".into(),
        status: "installed".into(),
        exit_code: 0,
        message: "升级成功".into(),
        install_log: String::new(),
    });
    deliver_clipboard_offer(
        server.coordinator(),
        &server.presenter_bridge,
        vec!["https://cdn.example.test/video.mp4".into()],
    );

    let host_resp = host_wait
        .join()
        .expect("join host wait")
        .expect("host WaitEventBatch reply");
    match host_resp {
        CorePipeResponse::EventBatch { batch, .. } => {
            assert!(
                batch.events.is_empty(),
                "non-UI WaitEventBatch must not steal queued UI events: {batch:?}"
            );
        }
        other => panic!("unexpected WaitEventBatch reply: {other:?}"),
    }
    assert_eq!(
        woke_modes.lock().expect("lock woke_modes").as_slice(),
        &[PresenterWakeMode::BackgroundToast],
        "clipboard offer must wake presenter when only non-UI subscriber is attached"
    );

    // Now a real UI presenter connects, takes Snapshot, then calls WaitEvents (flush_ui_queue=true).
    let mut ui = CoreIpcClient::connect_addr(addr).expect("connect ui");
    let snap_seq = match ui
        .request(&CorePipeRequest::Snapshot { request_id: 2 })
        .expect("ui snapshot")
    {
        CorePipeResponse::Snapshot {
            latest_sequence, ..
        } => latest_sequence,
        other => panic!("expected Snapshot, got {other:?}"),
    };
    let ui_events = match ui
        .request(&CorePipeRequest::WaitEvents {
            request_id: 3,
            after_sequence: snap_seq,
            timeout_ms: 1_000,
        })
        .expect("ui WaitEvents")
    {
        CorePipeResponse::Events { events, .. } => events,
        other => panic!("expected Events, got {other:?}"),
    };
    assert!(
        ui_events.iter().any(|env| matches!(
            &env.event,
            CoreEvent::UpdateInstallResult {
                latest,
                status,
                ..
            } if latest == "10.1.0" && status == "installed"
        )),
        "UI WaitEvents must receive deferred UpdateInstallResult after Snapshot: {ui_events:?}"
    );
    assert!(
        ui_events
            .iter()
            .any(|env| matches!(&env.event, CoreEvent::ClipboardOffer { urls } if urls.len() == 1)),
        "UI WaitEvents must receive queued ClipboardOffer: {ui_events:?}"
    );

    server.shutdown();
    assert!(worker.join().expect("join server").is_ok());
}

#[test]
fn shutdown_and_update_install_started_deliver_shutdown_to_ui_and_flush_checkpoint() {
    for via_install_update in [false, true] {
        let root = std::env::temp_dir().join(format!(
            "hls-v7-shutdown-order-{}-{via_install_update}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_nanos()
        ));
        let database = root.join("data.db");
        let server = CoreServer::open_path(&database).expect("open server");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let worker = server.serve(listener);

        let mut ui_sub = CoreIpcClient::connect_addr(addr).expect("connect ui subscriber");
        let initial_seq = server.coordinator().latest_sequence().expect("initial seq");
        let ui_thread = thread::spawn(move || {
            ui_sub.request(&CorePipeRequest::WaitEvents {
                request_id: 10,
                after_sequence: initial_seq,
                timeout_ms: 5_000,
            })
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !server.has_ui_subscribers() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.has_ui_subscribers());

        if via_install_update {
            server.trigger_update_install_shutdown_for_test();
        } else {
            let mut ctl = CoreIpcClient::connect_addr(addr).expect("connect ctl");
            ctl.command(CoreCommand::Shutdown)
                .expect("send Shutdown command");
        }

        let shutdown_seq = match ui_thread
            .join()
            .expect("join ui_thread")
            .expect("WaitEvents response")
        {
            CorePipeResponse::Events { events, .. } => events
                .iter()
                .find_map(|env| matches!(env.event, CoreEvent::Shutdown).then_some(env.sequence))
                .expect("UI subscriber must receive CoreEvent::Shutdown"),
            other => panic!("expected Events with Shutdown, got {other:?}"),
        };

        assert!(
            server.wait_until_stopped(Duration::from_secs(2)),
            "CoreServer must stop promptly (via_install_update={via_install_update})"
        );
        assert!(worker.join().expect("join server worker").is_ok());
        drop(server);

        let reopened = crate::CoreStore::open(&database).expect("reopen store");
        let persisted_seq = reopened
            .latest_sequence()
            .expect("read persisted checkpoint");
        assert!(
            persisted_seq >= shutdown_seq,
            "flush_for_shutdown must persist checkpoint >= Shutdown sequence ({persisted_seq} < {shutdown_seq})"
        );
        drop(reopened);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn queue_scheduler_latch_fires_across_calendar_days_and_honors_weekday_and_toggle_reset() {
    let mut latch = QueueSchedulerLatch::default();

    // Day 1 at 01:00 fires start once, then suppresses duplicate ticks in the same minute.
    assert_eq!(
        latch.step((20261126, "01:00"), true, true, "01:00", true, "07:30"),
        (false, true)
    );
    assert_eq!(
        latch.step((20261126, "01:00"), true, true, "01:00", true, "07:30"),
        (false, false)
    );

    // Day 1 at 07:30 fires stop once.
    assert_eq!(
        latch.step((20261126, "07:30"), true, true, "01:00", true, "07:30"),
        (true, false)
    );
    assert_eq!(
        latch.step((20261126, "07:30"), true, true, "01:00", true, "07:30"),
        (false, false)
    );

    // Day 2 at the exact same HH:mm MUST fire again (no multi-day permanent lock-up).
    assert_eq!(
        latch.step((20261127, "01:00"), true, true, "01:00", true, "07:30"),
        (false, true)
    );
    assert_eq!(
        latch.step((20261127, "07:30"), true, true, "01:00", true, "07:30"),
        (true, false)
    );

    // Disallowed weekday suppresses both edges without poisoning a later allowed day.
    assert_eq!(
        latch.step((20261128, "01:00"), false, true, "01:00", true, "07:30"),
        (false, false)
    );
    assert_eq!(
        latch.step((20261128, "01:00"), true, true, "01:00", true, "07:30"),
        (false, true)
    );

    // Toggling off and back on within the same minute clears the latch so re-enable works.
    assert_eq!(
        latch.step((20261128, "01:00"), true, false, "01:00", true, "07:30"),
        (false, false)
    );
    assert_eq!(
        latch.step((20261128, "01:00"), true, true, "01:00", true, "07:30"),
        (false, true)
    );
}

#[test]
fn pipe_clients_cannot_forge_task_progress() {
    let server = CoreServer::in_memory().unwrap();
    server
        .coordinator()
        .dispatch(CoreCommand::CreateTask {
            spec: TaskSpec {
                url: "https://cdn.test/forged.bin".into(),
                start_paused: true,
                ..Default::default()
            },
        })
        .unwrap();
    let response = (server.handler())(CorePipeRequest::Command {
        request_id: 9,
        command: CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 100,
            total_bytes: Some(100),
            speed_bytes_per_sec: 0,
            stage: "finished".into(),
            status: "completed".into(),
        },
    });
    assert!(matches!(
        response,
        CorePipeResponse::Error { ref code, .. } if code == "internal_command"
    ));
    let task = server
        .coordinator()
        .lock()
        .unwrap()
        .snapshot("task-1")
        .cloned()
        .unwrap();
    assert_eq!(task.status, "paused");
    server.shutdown();
}
