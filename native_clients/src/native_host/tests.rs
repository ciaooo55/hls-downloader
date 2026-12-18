use super::*;
use std::io::Cursor;

/// 测试后端：进程内 Core 或真实 IPC 连接，外加可注入的界面启动钩子。
/// 默认不启动任何界面进程。
struct TestBackend {
    core: HostCore,
    presenter_waker: Option<Box<dyn FnMut() -> Result<(), String>>>,
    workbench_opener: Option<Box<dyn FnMut() -> Result<(), String>>>,
}

#[allow(clippy::large_enum_variant)]
enum HostCore {
    Local(crate::PersistentCore),
    Remote(CoreIpcClient),
}

type TestSession = NativeHostSession<TestBackend>;

fn test_session(core: HostCore) -> TestSession {
    NativeHostSession::from_backend(TestBackend {
        core,
        presenter_waker: None,
        workbench_opener: None,
    })
}

fn in_memory_session() -> Result<TestSession, String> {
    Ok(test_session(HostCore::Local(
        crate::PersistentCore::in_memory()?,
    )))
}

impl TestSession {
    fn with_presenter_waker(mut self, waker: impl FnMut() -> Result<(), String> + 'static) -> Self {
        self.core.presenter_waker = Some(Box::new(waker));
        self
    }

    fn with_workbench_opener(
        mut self,
        opener: impl FnMut() -> Result<(), String> + 'static,
    ) -> Self {
        self.core.workbench_opener = Some(Box::new(opener));
        self
    }

    fn persist_handoff(&mut self, handoff: &Handoff) -> Result<(), String> {
        let encoded = serde_json::to_string(handoff)
            .map_err(|error| format!("encode v6 handoff {}: {error}", handoff.id))?;
        self.core.save_handoff(
            &handoff.id,
            &encoded,
            &handoff.status,
            handoff.task_id.as_deref(),
            handoff.created_at_ms,
        )
    }
}

impl TestBackend {
    fn local(&self) -> &crate::PersistentCore {
        match &self.core {
            HostCore::Local(core) => core,
            HostCore::Remote(_) => panic!("test expected local core"),
        }
    }

    fn save_handoff(
        &mut self,
        handoff_id: &str,
        json: &str,
        status: &str,
        task_id: Option<&str>,
        created_at_ms: u64,
    ) -> Result<(), String> {
        match &mut self.core {
            HostCore::Local(core) => {
                core.store_mut()
                    .save_handoff(handoff_id, json, status, task_id, created_at_ms)
            }
            HostCore::Remote(client) => {
                client.save_handoff(handoff_id, json, status, task_id, created_at_ms)
            }
        }
    }
}

impl HostBackend for TestBackend {
    fn handle(&mut self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String> {
        match &mut self.core {
            HostCore::Local(core) => core.handle(command),
            HostCore::Remote(client) => client.handle(command),
        }
    }

    fn confirm_live(&mut self) -> Result<(), String> {
        match &mut self.core {
            HostCore::Local(_) => Ok(()),
            HostCore::Remote(client) => client.confirm_live(),
        }
    }

    fn events_after(&mut self, after: u64, wait_ms: u64) -> Result<hls_client::EventBatch, String> {
        match &mut self.core {
            HostCore::Local(core) => core.event_batch_after(after),
            HostCore::Remote(client) => client.events_after(after, wait_ms),
        }
    }

    fn admit_handoff(&mut self, handoff_json: &str) -> Result<crate::CorePipeResponse, String> {
        match &mut self.core {
            HostCore::Local(core) => Ok(match core.admit_handoff(handoff_json) {
                Ok(encoded) => crate::CorePipeResponse::Handoffs {
                    request_id: 1,
                    items: vec![encoded],
                    next: None,
                },
                Err(message) => crate::CorePipeResponse::Error {
                    request_id: Some(1),
                    code: "handoff_failed".into(),
                    message,
                },
            }),
            HostCore::Remote(client) => client.admit_handoff(handoff_json),
        }
    }

    fn snapshot_tasks(&mut self) -> Result<Vec<TaskSnapshot>, String> {
        match &mut self.core {
            HostCore::Local(core) => Ok(core.tasks()),
            HostCore::Remote(client) => client.snapshot_tasks(),
        }
    }

    fn popup_settings(&mut self) -> Result<PopupSettingsSnapshot, String> {
        let core = match &mut self.core {
            HostCore::Local(core) => core,
            HostCore::Remote(client) => return client.popup_settings(),
        };
        let store = core.store();
        let speed_limit_kib = store.setting_u64("download_speed_limit_kib", 0)?;
        Ok(PopupSettingsSnapshot {
            takeover_enabled: store.setting_bool("browser_takeover_enabled", true)?,
            takeover_minimum_bytes: store.setting_u64("browser_takeover_minimum_bytes", 0)?,
            quick_download_enabled: store.setting_bool("browser_quick_download_enabled", false)?,
            speed_limit_enabled: store
                .setting_bool("download_speed_limit_enabled", speed_limit_kib > 0)?,
            speed_limit_kib,
            tvbox_configured: !store
                .setting_string("tvbox_endpoint", "")?
                .trim()
                .is_empty(),
        })
    }

    fn store_settings(
        &mut self,
        values: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), String> {
        match &mut self.core {
            HostCore::Local(core) => core.store_mut().set_settings(&values),
            HostCore::Remote(client) => HostBackend::store_settings(client, values),
        }
    }

    fn store_credential(
        &mut self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String> {
        match &mut self.core {
            HostCore::Local(core) => {
                core.store_mut()
                    .store_credential(credential_ref, protected_blob, kind)
            }
            HostCore::Remote(client) => {
                HostBackend::store_credential(client, credential_ref, protected_blob, kind)
            }
        }
    }

    fn delete_credential(&mut self, credential_ref: &str) -> Result<(), String> {
        match &mut self.core {
            HostCore::Local(core) => core.store_mut().delete_credential(credential_ref),
            HostCore::Remote(client) => HostBackend::delete_credential(client, credential_ref),
        }
    }

    fn query_handoffs(
        &mut self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String> {
        match &mut self.core {
            HostCore::Local(core) => {
                core.store()
                    .query_handoffs(handoff_id, client_request_id, pending_only)
            }
            HostCore::Remote(client) => {
                HostBackend::query_handoffs(client, handoff_id, client_request_id, pending_only)
            }
        }
    }

    fn subtitle(&mut self, request: Value) -> Result<Value, String> {
        match &mut self.core {
            HostCore::Local(_) => Err("字幕服务需要常驻 Core".into()),
            HostCore::Remote(client) => client.subtitle(request),
        }
    }

    fn launch_workbench(&mut self, launch_id: Option<&str>) -> Result<(), String> {
        match &mut self.core {
            HostCore::Local(_) => Ok(()),
            HostCore::Remote(client) => client.launch_workbench(launch_id),
        }
    }

    fn open_workbench(&mut self) -> Result<(), String> {
        if let Some(opener) = self.workbench_opener.as_mut() {
            return opener();
        }
        self.handle(CoreCommand::OpenMain { launch_id: None })
            .map_err(|error| format!("core:{error}"))?;
        self.launch_workbench(None)
    }

    fn wake_presenter(&mut self) -> Option<Result<(), String>> {
        self.presenter_waker.as_mut().map(|waker| waker())
    }
}

#[test]
fn rejects_unknown_operations_before_dispatch() {
    let mut session = in_memory_session().unwrap();
    let error = session
        .dispatch(&json!({"op": "delete_everything"}))
        .unwrap_err();
    assert!(error.contains("不支持"));
}

#[test]
fn media_push_rejects_invalid_kind_without_creating_a_request() {
    let mut session = in_memory_session().unwrap();
    let before = session.core.local().store().load_handoffs().unwrap();
    for mut message in [json!({}), json!({"kind": "unsupported"})] {
        message["op"] = json!("media_push");
        message["resource"] = json!({"url": "https://cdn.test/video.mp4"});
        assert!(session.dispatch(&message).unwrap_err().contains("投送类型"));
    }
    assert_eq!(
        session.core.local().store().load_handoffs().unwrap(),
        before
    );
    assert!(session.media_push_ui_request_id.is_none());
}

#[test]
fn browser_cannot_write_subtitle_configuration() {
    let mut session = in_memory_session().unwrap();
    let error = session
        .dispatch(&json!({"op": "subtitle", "request": {
            "action": "configure", "provider": "qwencloud", "clear_key": true
        }}))
        .unwrap_err();
    assert!(error.contains("主程序"));
}

#[test]
fn native_message_frame_roundtrip_is_little_endian() {
    let mut output = Vec::new();
    write_response(&mut output, &json!({"ok": true})).unwrap();
    let mut input = Cursor::new(output);
    let decoded = read_message(&mut input).unwrap().unwrap();
    assert_eq!(decoded["ok"], true);
}

#[test]
fn native_host_connection_and_handoff_io_ignore_unrelated_history() {
    let server = crate::CoreServer::in_memory().unwrap();
    let mut row = Handoff {
        id: String::new(),
        offer: crate::ResourceOffer {
            url: "https://cdn.test/history.bin".into(),
            ..Default::default()
        },
        filename: "history.bin".into(),
        title: "x".repeat(384 * 1024),
        mime_type: String::new(),
        size: 1,
        status: "accepted".into(),
        presentation: "presented".into(),
        task_id: None,
        created_at_ms: 1,
        request_id: String::new(),
        suppression: None,
    };
    for index in 0..12 {
        row.id = format!("history-{index}");
        row.request_id = format!("browser-{index}");
        server
            .coordinator()
            .save_handoff(
                &row.id,
                &serde_json::to_string(&row).unwrap(),
                &row.status,
                None,
                row.created_at_ms,
            )
            .unwrap();
    }
    let history = server.coordinator().load_handoffs().unwrap();
    assert!(
        crate::core_ipc::encode_message(&crate::CorePipeResponse::Handoffs {
            request_id: 1,
            items: history,
            next: None,
        })
        .is_err(),
        "The fixture must exceed the real IPC frame limit"
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut session = test_session(HostCore::Remote(client));
    assert_eq!(session.dispatch(&json!({"op":"ping"})).unwrap()["ok"], true);
    assert_eq!(
        session.handoff("history-7").unwrap().request_id,
        "browser-7"
    );
    assert!(session
        .core
        .query_handoffs(None, None, true)
        .unwrap()
        .is_empty());
    let matched = session
        .core
        .query_handoffs(None, Some("browser-7"), false)
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(
        serde_json::from_str::<Handoff>(&matched[0]).unwrap().id,
        "history-7"
    );
    row.id = "new-pending".into();
    row.title.clear();
    row.request_id = "browser-new".into();
    row.status = "pending".into();
    session.persist_handoff(&row).unwrap();
    assert_eq!(session.handoff("new-pending").unwrap().status, "pending");
    assert_eq!(
        session.core.query_handoffs(None, None, true).unwrap().len(),
        1
    );
    for index in 0..12 {
        row.id = format!("history-{index}");
        row.title = "x".repeat(384 * 1024);
        session.persist_handoff(&row).unwrap();
    }
    // Pending requests can also exceed one frame; the IPC client must read
    // every page instead of dropping requests or disconnecting the pipe.
    assert_eq!(
        session.core.query_handoffs(None, None, true).unwrap().len(),
        13
    );
    server.shutdown();
}

#[test]
fn download_credential_rollback_is_transactional() {
    let server = crate::CoreServer::in_memory().unwrap();
    server
        .coordinator()
        .set_setting("legal_terms_accepted", json!(false))
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut session = test_session(HostCore::Remote(client));

    session
        .core
        .store_credential("owned-failure", "protected", "browser_replay")
        .unwrap();
    let error = session
        .create_download_task(
            TaskSpec {
                url: "https://cdn.test/fail.bin".into(),
                filename: "fail.bin".into(),
                credential_ref: Some("owned-failure".into()),
                ..Default::default()
            },
            Some("owned-failure".into()),
        )
        .unwrap_err();
    assert!(error.contains("legal terms"), "{error}");
    assert_eq!(
        server
            .coordinator()
            .load_credential("owned-failure")
            .unwrap(),
        None
    );

    server
        .coordinator()
        .set_setting("legal_terms_accepted", json!(true))
        .unwrap();
    session
        .core
        .store_credential("owned-success", "protected", "browser_replay")
        .unwrap();
    let snapshot = session
        .create_download_task(
            TaskSpec {
                url: "https://cdn.test/success.bin".into(),
                filename: "success.bin".into(),
                credential_ref: Some("owned-success".into()),
                ..Default::default()
            },
            Some("owned-success".into()),
        )
        .unwrap();
    assert_eq!(snapshot.filename, "success.bin");
    assert_eq!(
        server
            .coordinator()
            .load_credential("owned-success")
            .unwrap()
            .as_deref(),
        Some("protected")
    );
    server.shutdown();
}

#[test]
fn offer_handoff_persistence_failure_rolls_back_browser_credential() {
    let mut session = in_memory_session().unwrap();
    session
        .core
        .store_credential("offer-owned-failure", "protected", "browser_replay")
        .unwrap();
    let error = session
        .rollback_browser_credential_on_error::<()>(
            Err("handoff persistence failed".into()),
            Some("offer-owned-failure"),
        )
        .unwrap_err();
    assert_eq!(error, "handoff persistence failed");
    assert_eq!(
        session
            .core
            .local()
            .store()
            .load_credential("offer-owned-failure")
            .unwrap(),
        None
    );
}

#[test]
fn browser_download_creates_a_durable_rust_task_without_http() {
    let mut session = in_memory_session().unwrap();
    let response = session
        .dispatch(&json!({
            "op": "download",
            "resource": {
                "url": "https://cdn.test/movie.m3u8",
                "filename": "movie.mp4",
                "title": "Movie",
                "resource_kind": "hls",
                "preferred_bandwidth": 2_500_000,
                "preferred_height": 720,
                "evidence": ["manifest_mime"],
                "confidence": 0.99
            }
        }))
        .unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["task"]["resource_kind"], "hls");
    assert_eq!(session.core.local().tasks().len(), 1);
    assert_eq!(session.core.local().store().load_tasks().unwrap().len(), 1);
    let specs = session.core.local().store().load_task_specs().unwrap();
    assert_eq!(specs[0].1.url, "https://cdn.test/movie.m3u8");
    assert_eq!(specs[0].1.preferred_bandwidth, 2_500_000);
    assert_eq!(specs[0].1.preferred_height, 720);
}

#[test]
fn invalid_or_oversized_variant_hints_fall_back_to_automatic_selection() {
    for (hint, expected) in [
        (json!("a\u{0}b"), String::new()),
        (json!("界".repeat(2049)), String::new()),
        (json!("界".repeat(2048)), "界".repeat(2048)),
        (json!(42), String::new()),
    ] {
        let resource = json!({"url":"https://cdn.test/manifest", "preferred_variant_id": hint});
        let offer = parse_offer(resource.as_object().unwrap(), false).unwrap();
        assert_eq!(offer.preferred_variant_id, expected);
    }
}

#[test]
fn browser_download_limits_are_unset_unless_explicitly_supplied() {
    for (limits, expected_workers, expected_speed) in [
        (json!({}), 0, 0),
        (json!({"concurrency": 3, "speed_limit_kib": 64}), 3, 64),
        (json!({"concurrency": 3}), 3, 0),
        (json!({"speed_limit_kib": 64}), 0, 64),
        (json!({"concurrency": 0, "speed_limit_kib": 0}), 0, 0),
        (json!({"concurrency": null, "speed_limit_kib": "64"}), 0, 0),
        (
            json!({"concurrency": -1, "speed_limit_kib": 4_294_967_296_u64}),
            0,
            0,
        ),
    ] {
        let mut session = in_memory_session().unwrap();
        let mut resource = limits;
        resource["url"] = json!("https://cdn.test/file.bin");
        session
            .dispatch(&json!({"op": "download", "resource": resource}))
            .unwrap();
        let specs = session.core.local().store().load_task_specs().unwrap();
        assert_eq!(specs[0].1.concurrency, expected_workers);
        assert_eq!(specs[0].1.speed_limit_kib, expected_speed);
    }
}

#[test]
fn manifest_response_length_is_not_the_downloaded_media_length() {
    for (kind, expected_size) in [
        ("hls", None),
        ("dash", None),
        ("live", None),
        ("file", Some(336)),
    ] {
        for operation in ["download", "offer"] {
            let mut session = in_memory_session().unwrap();
            let response = session.dispatch(&json!({
                "op": operation,
                "resource": {"url": "https://cdn.test/media", "filename": "media.mp4", "resource_kind": kind, "size": 336, "preferred_bandwidth": 2_500_000, "preferred_height": 720, "preferred_variant_id": "  v2  "}
            })).unwrap();
            if operation == "offer" {
                assert!(session.core.local().tasks().is_empty());
                session.dispatch(&json!({
                    "op": "accept_handoff", "handoff_id": response["handoff"]["id"], "filename": "media.mp4"
                })).unwrap();
            }
            let specs = session.core.local().store().load_task_specs().unwrap();
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].1.preferred_bandwidth, 2_500_000);
            assert_eq!(specs[0].1.preferred_height, 720);
            assert_eq!(specs[0].1.preferred_variant_id, "v2");
            assert_eq!(
                specs[0].1.expected_size, expected_size,
                "{kind} {operation}"
            );
        }
    }
}

#[test]
fn browser_download_reports_core_start_errors_instead_of_false_success() {
    let error = ensure_task_started(
        &[EventEnvelope {
            sequence: 1,
            event: CoreEvent::Error {
                code: "illegal_task_action".into(),
                message: "任务当前状态不允许操作: start".into(),
            },
        }],
        "task-1",
    )
    .unwrap_err();
    assert!(error.contains("illegal_task_action"), "{error}");
    assert!(error.contains("不允许操作"), "{error}");

    let snapshot = TaskSnapshot {
        task_id: "task-1".into(),
        ..Default::default()
    };
    assert!(ensure_task_started(
        &[EventEnvelope {
            sequence: 2,
            event: CoreEvent::TaskUpdated { snapshot },
        }],
        "task-1",
    )
    .is_ok());
}

#[test]
fn offer_is_idempotent_for_the_extension_request_id() {
    let mut session = in_memory_session().unwrap();
    let request = json!({
        "op": "offer",
        "resource": {
            "url": "https://cdn.test/setup.exe",
            "filename": "setup.exe",
            "resource_kind": "file",
            "client_request_id": "resource:1:abc"
        }
    });
    let first = session.dispatch(&request).unwrap();
    let persisted_after_first = session.core.query_handoffs(None, None, false).unwrap();
    let retry = json!({
        "op": "offer",
        "resource": {
            "url": "https://cdn.test/setup.exe",
            "filename": "setup.exe",
            "resource_kind": "file",
            "client_request_id": "resource:1:abc",
            "cookie": "session=retry-must-not-be-persisted"
        }
    });
    let second = session.dispatch(&retry).unwrap();
    assert_eq!(first["handoff"]["id"], second["handoff"]["id"]);
    let recovered = session
        .dispatch(&json!({
            "op": "handoff_status", "client_request_id": "resource:1:abc"
        }))
        .unwrap();
    assert_eq!(first["handoff"]["id"], recovered["handoff"]["id"]);
    assert_eq!(recovered["handoff"]["status"], "pending");
    let absent = session
        .dispatch(&json!({
            "op": "handoff_status", "client_request_id": "not-admitted"
        }))
        .unwrap();
    assert_eq!(absent["ok"], true);
    assert!(absent["handoff"].is_null());
    assert_eq!(persisted_after_first.len(), 1);
    assert_eq!(
        session.core.query_handoffs(None, None, false).unwrap(),
        persisted_after_first
    );
}

#[test]
fn credential_refs_advance_without_handoff_progress() {
    let first = next_credential_ref();
    let second = next_credential_ref();
    assert_ne!(first, second);
}

#[test]
fn handoff_admission_recovery_uses_original_id_and_requires_it() {
    let mut session = in_memory_session().unwrap();
    let offer = json!({"op": "recover_offer", "resource": {
        "url": "https://cdn.test/setup.exe", "filename": "setup.exe", "client_request_id": "journal-before-send"
    }});
    let first = session.dispatch(&offer).unwrap();
    let mut delayed = offer.clone();
    delayed["op"] = json!("offer");
    let second = session.dispatch(&delayed).unwrap();
    assert_eq!(first["handoff"]["id"], second["handoff"]["id"]);
    assert_eq!(
        session
            .core
            .query_handoffs(None, None, false)
            .unwrap()
            .len(),
        1
    );
    assert!(session.core.local().tasks().is_empty());
    assert!(session
        .dispatch(
            &json!({"op": "recover_offer", "resource": {"url": "https://cdn.test/setup.exe"}})
        )
        .is_err());
}

#[test]
fn browser_credentials_are_vaulted_or_rejected_without_echoing_them() {
    let mut session = in_memory_session().unwrap();
    let result = session.dispatch(&json!({
        "op": "offer",
        "resource": {
            "url": "https://cdn.test/file.bin",
            "filename": "file.bin",
            "cookie": "session=secret",
            "request_headers": {"authorization": "Bearer secret"}
        }
    }));
    let encoded = match result {
        Ok(response) => response.to_string().to_ascii_lowercase(),
        Err(error) => error.to_ascii_lowercase(),
    };
    assert!(!encoded.contains("session=secret"));
    assert!(!encoded.contains("bearer secret"));
    assert!(!encoded.contains("authorization"));
    assert!(!encoded.contains("cookie"));
    #[cfg(not(windows))]
    assert!(encoded.contains("dpapi"));
}

#[test]
fn ordinary_browser_headers_are_replay_context() {
    let payload = json!({
        "request_headers": { "X-Playback-Session": "session-1" }
    });
    assert!(contains_browser_context(payload.as_object().unwrap()));
}

#[test]
fn ping_reports_the_connected_extension_and_selects_its_update_page() {
    let mut session = in_memory_session().unwrap();
    for (message, browser, version, url) in [
        (
            json!({"op":"ping","browser":"firefox","version":"7.0.3"}),
            "Firefox",
            "7.0.3",
            FIREFOX_ADDON_URL,
        ),
        (
            json!({"op":"ping","browser":"edge","version":"11.0.2"}),
            "Edge",
            "11.0.2",
            CHROMIUM_RELEASE_URL,
        ),
        (json!({"op":"ping"}), "", "", CHROMIUM_RELEASE_URL),
    ] {
        let sequence = session.core.local().latest_sequence();
        let response = session.dispatch(&message).unwrap();
        assert_eq!(response["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(response["extension_release_url"], url);
        assert!(session
            .core
            .local()
            .events_after(sequence, 8)
            .iter()
            .any(|event| matches!(
                &event.event,
                CoreEvent::BrowserStatus { browser: name, version: reported, connected: true, .. }
                    if name == browser && reported == version
            )));
    }
}

#[test]
fn v7_ping_does_not_advertise_fastapi_loopback() {
    let mut session = in_memory_session().unwrap();
    let response = session.dispatch(&json!({"op": "ping"})).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["protocol"], "hls-downloader-v7-core");
    assert_eq!(response["tvbox_configured"], false);
    assert!(response.get("bridge_base").is_none());
    assert!(response.get("bridge_token").is_none());
    let encoded = response.to_string();
    assert!(!encoded.contains("bridge_base"));
    assert!(!encoded.contains("bridge_token"));
    assert!(!encoded.contains("8765"));

    session
        .core
        .set_settings_batch(std::collections::BTreeMap::from([(
            "tvbox_endpoint".to_string(),
            json!("http://192.168.1.50:9978"),
        )]))
        .unwrap();
    let configured_ping = session.dispatch(&json!({"op": "ping"})).unwrap();
    assert_eq!(configured_ping["tvbox_configured"], true);
    let toggled = session
        .dispatch(&json!({"op": "set_takeover_settings", "quick_download_enabled": true}))
        .unwrap();
    assert_eq!(toggled["tvbox_configured"], true);
}

#[test]
fn offer_coerces_non_http_methods() {
    let mut session = in_memory_session().unwrap();
    let response = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/a.bin",
                "filename": "a.bin",
                "request_method": "CONNECT\r\nHost: evil"
            }
        }))
        .unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["handoff"]["request_method"], "GET");
    let post = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/post.bin",
                "filename": "post.bin",
                "request_method": "post"
            }
        }))
        .unwrap();
    assert_eq!(post["handoff"]["request_method"], "POST");
}

#[test]
fn media_push_returns_a_request_id() {
    let mut session = in_memory_session().unwrap();
    let response = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "tvbox",
            "resource": {
                "url": "https://cdn.test/live.m3u8",
                "title": "Demo"
            }
        }))
        .unwrap();
    assert_eq!(response["ok"], true);
    assert!(!response["id"].as_str().unwrap_or("").is_empty());
    let status = session
        .dispatch(&json!({
            "op": "media_push_status",
            "request_id": response["id"]
        }))
        .unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["status"], "pending");
}

#[cfg(not(windows))]
#[test]
fn media_push_with_secrets_fails_closed_without_dpapi_and_rejects_post() {
    // 非 Windows 平台没有 DPAPI：带凭据的投送必须拒绝，不能把 Cookie/请求头以明文落库。
    let mut session = in_memory_session().unwrap();
    let error = session
        .dispatch(&json!({
            "op":"media_push", "kind":"cast", "resource":{
                "url":"https://cdn.test/media", "request_method":"GET", "resource_kind":"dash",
                "cookie":"sid=private", "request_headers":{"Authorization":"Bearer private"},
                "request_contexts":{"https://cdn.test":{"cookie":"sid=scoped"}}
            }
        }))
        .unwrap_err();
    assert!(error.contains("DPAPI"), "{error}");
    let rows = session.core.query_handoffs(None, None, false).unwrap();
    assert!(rows
        .iter()
        .all(|row| !row.contains("private") && !row.contains("scoped")));
    assert!(session
        .dispatch(&json!({"op":"media_push","kind":"cast","resource":{
            "url":"https://cdn.test/media.m3u8", "request_method":"POST", "request_body":"once=1"
        }}))
        .unwrap_err()
        .contains("非 GET"));
}

#[cfg(windows)]
#[test]
fn media_push_vaults_context_without_exposing_secrets_and_rejects_post() {
    let mut session = in_memory_session().unwrap();
    let response = session
        .dispatch(&json!({
            "op":"media_push", "kind":"cast", "resource":{
                "url":"https://cdn.test/media", "request_method":"GET", "resource_kind":"dash",
                "cookie":"sid=private", "request_headers":{"Authorization":"Bearer private"},
                "request_contexts":{"https://cdn.test":{"cookie":"sid=scoped"}}
            }
        }))
        .unwrap();
    let id = response["id"].as_str().unwrap();
    let rows = session.core.query_handoffs(Some(id), None, false).unwrap();
    let stored: MediaPushRequest = serde_json::from_str(&rows[0]).unwrap();
    assert_eq!(stored.mime_type, "application/dash+xml");
    assert!(!rows[0].contains("private") && !rows[0].contains("scoped"));
    let HostCore::Local(core) = &mut session.core.core else {
        unreachable!()
    };
    let reference = stored.credential_ref.as_ref().unwrap();
    let blob = core.store().load_credential(reference).unwrap().unwrap();
    let plain = CredentialVault.unprotect(&blob).unwrap();
    assert!(
        plain.contains("sid=private")
            && plain.contains("Bearer private")
            && plain.contains("sid=scoped")
    );
    core.handle(CoreCommand::ResolveMediaPush {
        request_id: id.into(),
        status: "canceled".into(),
        message: String::new(),
        location: String::new(),
    })
    .unwrap();
    assert!(core.store().load_credential(reference).unwrap().is_none());
    assert!(session
        .dispatch(&json!({"op":"media_push","kind":"cast","resource":{
            "url":"https://cdn.test/media.m3u8", "request_method":"POST", "request_body":"once=1"
        }}))
        .unwrap_err()
        .contains("非 GET"));
}

#[test]
fn workbench_receipts_are_scoped_to_the_launch() {
    let mut session = in_memory_session().unwrap();
    let first = session.dispatch(&json!({"op": "activate"})).unwrap();
    let second = session.dispatch(&json!({"op": "activate"})).unwrap();
    assert_eq!(first["stage"], "launching");
    assert_ne!(first["launch_id"], second["launch_id"]);
    let query = |launch: &Value| {
        json!({
            "op": "workbench_status",
            "launch_id": launch["launch_id"],
            "since_sequence": launch["since_sequence"],
            "wait_ms": 0,
        })
    };
    let send = |session: &mut TestSession, launch: &Value, surface: &str| {
        session
            .core
            .handle(CoreCommand::UiReady {
                launch_id: launch["launch_id"].as_str().unwrap().into(),
                surface: surface.into(),
            })
            .unwrap();
    };
    send(&mut session, &second, "main_failed");
    assert_eq!(session.dispatch(&query(&first)).unwrap()["failed"], false);
    assert_eq!(session.dispatch(&query(&second)).unwrap()["failed"], true);
    send(&mut session, &first, "main");
    assert_eq!(session.dispatch(&query(&first)).unwrap()["ready"], true);
    assert_eq!(session.dispatch(&query(&second)).unwrap()["ready"], false);
}

#[test]
fn workbench_status_requires_launch_identity_and_cursor() {
    let mut session = in_memory_session().unwrap();
    assert!(session
        .dispatch(&json!({"op": "workbench_status"}))
        .unwrap_err()
        .contains("启动编号"));
    assert!(session
        .dispatch(&json!({"op": "workbench_status", "launch_id": "current"}))
        .unwrap_err()
        .contains("启动序号"));
}

#[test]
fn media_push_returns_core_overlap_rejection_without_reopening_ui() {
    let mut session = in_memory_session().unwrap();
    let first = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "tvbox",
            "resource": {
                "url": "https://cdn.test/first.m3u8",
                "title": "First"
            }
        }))
        .unwrap();
    assert_eq!(first["status"], "pending");

    let sequence_before_second = session.core.local().latest_sequence();
    let second = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "cast",
            "resource": {
                "url": "https://cdn.test/second.m3u8",
                "title": "Second"
            }
        }))
        .unwrap();
    let second_id = second["id"].as_str().unwrap().to_string();
    assert_eq!(second["ok"], true);
    assert_eq!(second["status"], "failed");
    assert!(second["message"]
        .as_str()
        .is_some_and(|message| message.contains("已有投送请求")));

    let events = session.core.local().events_after(sequence_before_second, 8);
    assert!(events.iter().any(|event| matches!(
        &event.event,
        CoreEvent::MediaPushResolved { request }
            if request.id == second_id && request.status == "failed"
    )));
    assert!(!events
        .iter()
        .any(|event| matches!(&event.event, CoreEvent::UiShow { .. })));

    let persisted = session
        .dispatch(&json!({
            "op": "media_push_status",
            "request_id": second_id
        }))
        .unwrap();
    assert_eq!(persisted["ok"], true);
    assert_eq!(persisted["status"], "failed");
}

#[test]
fn media_push_overlap_after_host_restart_reopens_restored_picker() {
    let mut core = crate::PersistentCore::in_memory().unwrap();
    core.handle(CoreCommand::RequestMediaPush {
        request: MediaPushRequest {
            id: "media-push-restored".into(),
            push_kind: "tvbox".into(),
            url: "https://cdn.test/restored.m3u8".into(),
            title: "Restored".into(),
            status: "pending".into(),
            message: "等待在桌面下载器中选择接收设备".into(),
            location: String::new(),
            credential_ref: None,
            mime_type: String::new(),
            created_at_ms: unix_time_ms(),
        },
    })
    .unwrap();
    let sequence_before_retry = core.latest_sequence();
    let mut session = test_session(HostCore::Local(core));

    let retry = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "cast",
            "resource": {
                "url": "https://cdn.test/retry.m3u8",
                "title": "Retry"
            }
        }))
        .unwrap();
    let retry_id = retry["id"].as_str().unwrap().to_string();
    assert_eq!(retry["status"], "failed");
    assert!(retry["message"]
        .as_str()
        .is_some_and(|message| message.contains("已有投送请求")));

    let events = session.core.local().events_after(sequence_before_retry, 8);
    assert!(events.iter().any(|event| matches!(
        &event.event,
        CoreEvent::MediaPushResolved { request }
            if request.id == retry_id && request.status == "failed"
    )));
    assert!(events.iter().any(|event| matches!(
        &event.event,
        CoreEvent::UiShow { surface } if surface == "main"
    )));
    assert_eq!(
        session.media_push_ui_request_id.as_deref(),
        Some("media-push-restored")
    );
}

#[test]
fn media_push_new_request_reopens_ui_after_previous_request_resolves() {
    let mut session = in_memory_session().unwrap();
    let first = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "tvbox",
            "resource": {
                "url": "https://cdn.test/first.m3u8",
                "title": "First"
            }
        }))
        .unwrap();
    let first_id = first["id"].as_str().unwrap().to_string();
    session
        .core
        .handle(CoreCommand::ResolveMediaPush {
            request_id: first_id,
            status: "canceled".into(),
            message: "用户取消".into(),
            location: String::new(),
        })
        .unwrap();

    let sequence_before_second = session.core.local().latest_sequence();
    let second = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "cast",
            "resource": {
                "url": "https://cdn.test/second.m3u8",
                "title": "Second"
            }
        }))
        .unwrap();
    let second_id = second["id"].as_str().unwrap().to_string();
    assert_eq!(second["status"], "pending");
    assert_ne!(second_id, first["id"]);

    let events = session.core.local().events_after(sequence_before_second, 8);
    assert!(events.iter().any(|event| matches!(
        &event.event,
        CoreEvent::UiShow { surface } if surface == "main"
    )));
    assert_eq!(
        session.media_push_ui_request_id.as_deref(),
        Some(second_id.as_str())
    );
}

#[test]
fn ui_accept_updates_handoff_status_with_task_fields() {
    let mut session = in_memory_session().unwrap();
    let offered = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/setup.exe",
                "filename": "setup.exe",
                "title": "Setup",
                "size": 2048,
                "resource_kind": "file"
            }
        }))
        .unwrap();
    let id = offered["handoff"]["id"].as_str().unwrap().to_string();
    session
        .dispatch(&json!({
            "op": "accept_handoff",
            "handoff_id": id,
            "filename": "setup.exe"
        }))
        .unwrap();
    let status = session
        .dispatch(&json!({
            "op": "handoff_status",
            "handoff_id": id
        }))
        .unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["handoff"]["status"], "accepted");
    assert_eq!(status["handoff"]["filename"], "setup.exe");
    assert_eq!(status["handoff"]["task_status"], "queued");
    assert!(status["handoff"]["task_id"]
        .as_str()
        .unwrap()
        .starts_with("task-"));
    let task_id = status["handoff"]["task_id"].as_str().unwrap();
    session
        .core
        .handle(CoreCommand::TaskAction {
            task_id: task_id.into(),
            action: "delete".into(),
        })
        .unwrap();
    let removed = session
        .dispatch(&json!({"op": "handoff_status", "handoff_id": id}))
        .unwrap();
    assert_eq!(removed["handoff"]["status"], "accepted");
    assert_eq!(removed["handoff"]["task_id"], task_id);
    assert_eq!(removed["handoff"]["task_missing"], true);
}

#[test]
fn browser_offer_rejects_javascript_and_file_urls() {
    let mut session = in_memory_session().unwrap();
    let sequence_before_invalid = session.core.local().latest_sequence();
    let javascript = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "javascript:alert(1)",
                "cookie": "session=must-not-be-vaulted"
            }
        }))
        .unwrap_err();
    assert!(javascript.contains("不受支持"));
    let invalid_download = session
        .dispatch(&json!({
            "op": "download",
            "resource": {
                "url": "javascript:alert(2)",
                "cookie": "session=must-not-be-vaulted"
            }
        }))
        .unwrap_err();
    assert!(invalid_download.contains("不受支持"));
    let file = session
        .dispatch(&json!({
            "op": "offer",
            "resource": { "url": "file:///C:/Windows/notepad.exe" }
        }))
        .unwrap_err();
    assert!(file.contains("不受支持"));
    for url in [
        "blob:https://site.test/opaque",
        "data:application/octet-stream;base64,AA==",
    ] {
        let rejected = session
            .dispatch(&json!({
                "op": "offer",
                "resource": { "url": url }
            }))
            .unwrap_err();
        assert!(rejected.contains("不受支持"));
    }
    let bom = session
        .dispatch(&json!({
            "op": "offer",
            "resource": { "url": "\u{feff}javascript:alert(1)" }
        }))
        .unwrap_err();
    assert!(bom.contains("不受支持"));
    let nul = session
        .dispatch(&json!({
            "op": "offer",
            "resource": { "url": "https://cdn.test/a.bin\u{0000}.gif" }
        }))
        .unwrap_err();
    assert!(nul.contains("不受支持"));
    let msdt = session
        .dispatch(&json!({
            "op": "offer",
            "resource": { "url": "ms-msdt:foo" }
        }))
        .unwrap_err();
    assert!(msdt.contains("不受支持"));
    // 只检查当前会话的副作用；其他测试可以并行生成自己的交接序号。
    assert!(session
        .core
        .query_handoffs(None, None, false)
        .unwrap()
        .is_empty());
    assert!(session.core.snapshot_tasks().unwrap().is_empty());
    assert_eq!(
        session.core.local().latest_sequence(),
        sequence_before_invalid
    );
}

#[test]
fn inline_browser_export_checks_bytes_and_never_uses_a_page_supplied_path() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("data.db");
    let id = next_handoff_id();
    let mut resource = json!({
        "url":"blob:https://site.test/opaque", "size":3, "filename":"../AGENTS.md",
        "client_request_id":"export:1"
    });
    let stage = |resource: &Value, content: &str| {
        stage_browser_export(&database, &id, resource.as_object().unwrap(), content)
    };
    assert!(stage(&resource, "QQ==").is_err());
    assert!(stage(&resource, "!!!!").is_err());
    let path = stage(&resource, "QUJD").unwrap();
    assert_eq!(
        path,
        temp.path()
            .join("browser-exports")
            .join(format!("{id}.part"))
    );
    assert!(stage(&resource, "REVG").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"ABC");
    resource["local_source_path"] = json!(path);
    assert!(stage(&resource, "QUJD").is_err());
}

#[test]
fn local_file_offer_requires_an_absolute_existing_file_with_matching_size() {
    let mut session = in_memory_session().unwrap();
    let source = std::env::temp_dir().join(format!("hls-local-offer-{}", next_handoff_id()));
    let bytes = b"browser payload";
    std::fs::write(&source, bytes).unwrap();
    let source_payload = source.to_string_lossy().into_owned();
    let accepted = session
        .dispatch(&json!({
            "op": "offer_local_file",
            "resource": {
                "url": "blob:https://site.test/opaque",
                "local_source_path": &source_payload,
                "filename": "saved.bin",
                "size": bytes.len()
            }
        }))
        .unwrap();
    let handoff_id = accepted["handoff"]["id"].as_str().unwrap();
    let canonical = std::fs::canonicalize(&source).unwrap();
    let canonical = canonical.to_string_lossy();
    assert_eq!(
        session
            .handoff(handoff_id)
            .unwrap()
            .offer
            .local_source_path
            .as_deref(),
        Some(canonical.as_ref())
    );
    let wrong_size = session
        .dispatch(&json!({
            "op": "offer_local_file",
            "resource": {
                "url": "data:application/octet-stream;base64,AA==",
                "local_source_path": &source_payload,
                "filename": "saved.bin",
                "size": bytes.len() - 1
            }
        }))
        .unwrap_err();
    assert!(wrong_size.contains("大小不匹配"));
    let relative_path = session
        .dispatch(&json!({
            "op": "offer_local_file",
            "resource": {
                "url": "blob:https://site.test/opaque",
                "local_source_path": "relative.bin",
                "filename": "saved.bin",
                "size": bytes.len()
            }
        }))
        .unwrap_err();
    assert!(relative_path.contains("绝对路径"));
    let _ = std::fs::remove_file(source);
}

#[test]
fn write_response_replaces_oversized_payload_with_correlatable_fallback_error() {
    assert_eq!(MAX_OUTBOUND_MESSAGE_BYTES, 1_000_000);
    const { assert!(MAX_OUTBOUND_MESSAGE_BYTES <= 1_048_576) };
    let mut output = Vec::new();
    let oversized = json!({
        "ok": true,
        "__request_id": "req-oversized-42",
        "blob": "x".repeat(MAX_OUTBOUND_MESSAGE_BYTES),
    });
    write_response(&mut output, &oversized).unwrap();
    assert!(output.len() >= 4 && output.len() - 4 <= MAX_OUTBOUND_MESSAGE_BYTES);
    let decoded = read_message(&mut Cursor::new(output))
        .unwrap()
        .expect("expected fallback response frame");
    assert_eq!(decoded["ok"], false);
    assert_eq!(decoded["error"], "Native Messaging 响应过大");
    assert_eq!(decoded["__request_id"], "req-oversized-42");
}

#[test]
fn broken_pipe_drops_session_and_reconnects_on_retry_or_next_request() {
    let mut session = Some(1u32);
    let mut opened = 1u32;
    let mut observed_policies = Vec::new();
    // Read-only op auto-retries once on Core IPC close / broken pipe, using
    // ExistingOnly so a clean shutdown never respawns Core.
    let response = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "handoff_status"}),
        |msg| core_connect_policy_with(msg, false),
        |policy| {
            observed_policies.push(policy);
            opened += 1;
            Ok(opened)
        },
        |active, _| {
            if *active == 1 {
                Err("Core IPC closed".into())
            } else {
                Ok(json!({"ok": true, "session": *active}))
            }
        },
    );
    assert_eq!(response["ok"], true);
    assert_eq!(response["session"], 2);
    assert_eq!(session, Some(2));
    assert_eq!(observed_policies, vec![CoreConnectPolicy::ExistingOnly]);

    // Mutating ops must NOT auto-replay even on pipe write failure (multi-RPC
    // operations may have already committed an earlier step).
    let mut dispatches = 0usize;
    let write_fail = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "media_push"}),
        |msg| core_connect_policy_with(msg, false),
        |policy| {
            observed_policies.push(policy);
            opened += 1;
            Ok(opened)
        },
        |_, _| {
            dispatches += 1;
            Err("Core pipe write: broken pipe".into())
        },
    );
    assert_eq!(dispatches, 1);
    assert_eq!(write_fail["code"], "core_unreachable");
    assert_eq!(session, None);

    // Next `ping` reconnects with ExistingOnly when user-shutdown is active,
    // and AllowAutostart when no user-shutdown marker is present.
    let recovered = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "ping"}),
        |msg| core_connect_policy_with(msg, true),
        |policy| {
            observed_policies.push(policy);
            opened += 1;
            Ok(opened)
        },
        |active, _| Ok(json!({"ok": true, "session": *active})),
    );
    assert_eq!(recovered["ok"], true);
    assert_eq!(recovered["session"], 3);
    assert_eq!(session, Some(3));
    assert_eq!(
        observed_policies,
        vec![
            CoreConnectPolicy::ExistingOnly,
            CoreConnectPolicy::ExistingOnly
        ]
    );
}

#[test]
fn transport_error_response_clears_cached_session() {
    let mut session = Some(1u32);
    let response = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "offer"}),
        |msg| core_connect_policy_with(msg, false),
        |_| Ok(2u32),
        |_, _| Ok(json!({"ok": false, "transport_error": true, "error": "pipe closed"})),
    );
    assert_eq!(response["transport_error"], true);
    assert_eq!(session, None);

    let mut session = Some(1u32);
    let response = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "workbench_status"}),
        |msg| core_connect_policy_with(msg, false),
        |_| Ok(2u32),
        |_, _| Ok(json!({"ok": false, "code": "core_unreachable", "error": "eof"})),
    );
    assert_eq!(response["code"], "core_unreachable");
    assert_eq!(session, None);
}

#[test]
fn core_connect_policy_classifies_passive_and_explicit_ops() {
    // Explicit user launch/action ops always allow autostart, even after tray quit.
    for message in [
        json!({"op": "activate"}),
        json!({"op": "offer"}),
        json!({"op": "download"}),
        json!({"op": "media_push"}),
    ] {
        for user_shutdown in [false, true] {
            assert_eq!(
                core_connect_policy_with(&message, user_shutdown),
                CoreConnectPolicy::AllowAutostart,
                "expected autostart for {message} (user_shutdown={user_shutdown})"
            );
        }
    }

    // `ping`, `offer_local_file`, and `recover_offer` cold-start Core on
    // fresh/normal startup, but MUST NOT autostart once the user has
    // explicitly quit from the tray.
    for message in [
        json!({"op": "ping"}),
        json!({"op": "ping", "interactive": true}),
        json!({"op": "offer_local_file"}),
        json!({"op": "recover_offer"}),
    ] {
        assert_eq!(
            core_connect_policy_with(&message, false),
            CoreConnectPolicy::AllowAutostart,
            "conditional autostart op must autostart when user has not tray-quit: {message}"
        );
        assert_eq!(
            core_connect_policy_with(&message, true),
            CoreConnectPolicy::ExistingOnly,
            "conditional autostart op must never respawn Core after tray quit: {message}"
        );
    }

    // Passive/polling/background ops NEVER autostart Core in either state.
    for message in [
        json!({"op": "handoff_status", "handoff_id": "h-1"}),
        json!({"op": "media_push_status", "request_id": "m-1"}),
        json!({"op": "workbench_status", "launch_id": "l-1", "since_sequence": 0}),
        json!({"op": "set_takeover_settings", "enabled": false}),
        json!({"op": "subtitle", "request": {"action": "configuration"}}),
        json!({"op": "accept_handoff", "handoff_id": "h-1"}),
        json!({"op": "reject_handoff", "handoff_id": "h-1"}),
        json!({"op": "list_tasks"}),
        json!({"op": "get_settings"}),
        json!({"op": "poll_refresh_requests"}),
        json!({"op": "unknown_op"}),
        json!({}),
    ] {
        for user_shutdown in [false, true] {
            assert_eq!(
                core_connect_policy_with(&message, user_shutdown),
                CoreConnectPolicy::ExistingOnly,
                "passive/background op must never autostart Core: {message} (user_shutdown={user_shutdown})"
            );
        }
    }
}

#[test]
fn passive_ops_when_core_absent_never_autostart_and_return_core_unreachable() {
    // 1. Fresh/cold profile (no tray-quit marker): `ping` cold-starts Core.
    let mut cold_session: Option<TestSession> = None;
    let mut cold_autostarts = 0usize;
    let cold_ping = dispatch_session_message_with_policy(
        &mut cold_session,
        &json!({"op": "ping"}),
        |msg| core_connect_policy_with(msg, false),
        |policy| {
            assert_eq!(policy, CoreConnectPolicy::AllowAutostart);
            cold_autostarts += 1;
            in_memory_session()
        },
        |active, msg| active.dispatch(msg),
    );
    assert_eq!(cold_ping["ok"], true, "cold_ping={cold_ping}");
    assert_eq!(cold_ping["protocol_version"], V7_PROTOCOL_VERSION);
    assert_eq!(cold_autostarts, 1);
    assert!(cold_session.is_some());

    // 2. After tray quit (`user_shutdown_active = true`), `ping` AND all
    // passive/background ops must fail with `core_unreachable` and zero autostart.
    let mut session: Option<TestSession> = None;
    let mut autostart_calls = 0usize;
    let mut existing_only_calls = 0usize;

    for message in [
        json!({"op": "ping"}),
        json!({"op": "ping", "interactive": true}),
        json!({"op": "handoff_status", "handoff_id": "handoff-1"}),
        json!({"op": "media_push_status", "request_id": "media-push-1"}),
        json!({"op": "workbench_status", "launch_id": "launch-1", "since_sequence": 0}),
        json!({"op": "set_takeover_settings", "enabled": true}),
        json!({"op": "offer_local_file", "resource": {"url": "blob:https://site.test/x"}}),
        json!({"op": "recover_offer", "resource": {"url": "https://cdn.test/a.bin", "client_request_id": "r-1"}}),
        json!({"op": "subtitle", "request": {"action": "configuration"}}),
        json!({"op": "list_tasks"}),
        json!({"op": "get_settings"}),
        json!({"op": "poll_refresh_requests"}),
    ] {
        let response = dispatch_session_message_with_policy(
            &mut session,
            &message,
            |msg| core_connect_policy_with(msg, true),
            |policy| match policy {
                CoreConnectPolicy::ExistingOnly => {
                    existing_only_calls += 1;
                    Err("Core not running".into())
                }
                CoreConnectPolicy::AllowAutostart => {
                    autostart_calls += 1;
                    in_memory_session()
                }
            },
            |active, msg| active.dispatch(msg),
        );
        assert_eq!(
            response["ok"], false,
            "message={message} response={response}"
        );
        assert_eq!(
            response["code"], "core_unreachable",
            "message={message} response={response}"
        );
        assert_eq!(
            response["error_code"], "user_shutdown",
            "message={message} response={response}"
        );
        assert_eq!(
            response["user_shutdown"], true,
            "message={message} response={response}"
        );
        assert_eq!(response["stage"], "core");
        assert!(
            !response["error"].as_str().unwrap_or("").is_empty(),
            "message={message} response={response}"
        );
        assert!(session.is_none());
    }

    assert_eq!(autostart_calls, 0);
    assert_eq!(existing_only_calls, 12);
}

#[test]
fn passive_ops_after_core_shutdown_do_not_respawn_core() {
    let server = crate::CoreServer::in_memory().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut session = Some(test_session(HostCore::Remote(client)));
    let user_shutdown = std::sync::atomic::AtomicBool::new(false);

    let autostart_calls = std::sync::atomic::AtomicUsize::new(0);
    let mut open = |policy| match policy {
        CoreConnectPolicy::ExistingOnly => {
            CoreIpcClient::connect_addr_timeout(addr, Duration::from_millis(25))
                .map(|client| test_session(HostCore::Remote(client)))
        }
        CoreConnectPolicy::AllowAutostart => {
            autostart_calls.fetch_add(1, Ordering::SeqCst);
            in_memory_session()
        }
    };

    // Live Core answers ping normally.
    let live_ping = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "ping"}),
        |msg| core_connect_policy_with(msg, user_shutdown.load(Ordering::SeqCst)),
        &mut open,
        |active, msg| active.dispatch(msg),
    );
    assert_eq!(live_ping["ok"], true);
    assert_eq!(autostart_calls.load(Ordering::SeqCst), 0);

    // Simulate Tray "退出下载引擎" (record user-shutdown marker + `CoreCommand::Shutdown`).
    user_shutdown.store(true, Ordering::SeqCst);
    let mut shutdown_client = CoreIpcClient::connect_addr(addr).unwrap();
    shutdown_client.command(CoreCommand::Shutdown).unwrap();
    drop(shutdown_client);
    worker.join().unwrap().unwrap();

    // Passive heartbeats & background ops must drop the dead session,
    // return `core_unreachable`, and never request autostart.
    for message in [
        json!({"op": "ping"}),
        json!({"op": "ping", "interactive": true}),
        json!({"op": "handoff_status", "handoff_id": "handoff-1"}),
        json!({"op": "media_push_status", "request_id": "media-push-1"}),
        json!({"op": "set_takeover_settings", "enabled": false}),
        json!({"op": "subtitle", "request": {"action": "configuration"}}),
    ] {
        let response = dispatch_session_message_with_policy(
            &mut session,
            &message,
            |msg| core_connect_policy_with(msg, user_shutdown.load(Ordering::SeqCst)),
            &mut open,
            |active, msg| active.dispatch(msg),
        );
        assert_eq!(
            response["ok"], false,
            "message={message} response={response}"
        );
        assert_eq!(
            response["code"], "core_unreachable",
            "message={message} response={response}"
        );
        assert_eq!(
            response["error_code"], "user_shutdown",
            "message={message} response={response}"
        );
        assert_eq!(
            response["user_shutdown"], true,
            "message={message} response={response}"
        );
        assert_eq!(response["stage"], "core");
        assert!(session.is_none());
    }
    assert_eq!(autostart_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn explicit_launch_and_action_ops_autostart_core_when_absent_or_after_shutdown() {
    // 1. Cold start (session == None) for explicit user-initiated ops, even
    // when the user-shutdown marker is active from an earlier tray quit.
    for (message, check_field) in [
        (json!({"op": "activate"}), "activated"),
        (
            json!({
                "op": "offer",
                "resource": {
                    "url": "https://cdn.test/video.mp4",
                    "filename": "video.mp4",
                    "resource_kind": "file",
                    "client_request_id": "explicit-offer-1"
                }
            }),
            "handoff",
        ),
        (
            json!({
                "op": "download",
                "resource": {
                    "url": "https://cdn.test/movie.m3u8",
                    "filename": "movie.mp4",
                    "resource_kind": "hls"
                }
            }),
            "task",
        ),
        (
            json!({
                "op": "media_push",
                "kind": "tvbox",
                "resource": {
                    "url": "https://cdn.test/live.m3u8",
                    "title": "Live"
                }
            }),
            "id",
        ),
    ] {
        let mut session: Option<TestSession> = None;
        let mut autostart_calls = 0usize;
        let response = dispatch_session_message_with_policy(
            &mut session,
            &message,
            |msg| core_connect_policy_with(msg, true),
            |policy| {
                assert_eq!(policy, CoreConnectPolicy::AllowAutostart);
                autostart_calls += 1;
                in_memory_session()
            },
            |active, msg| active.dispatch(msg),
        );
        assert_eq!(
            response["ok"], true,
            "message={message} response={response}"
        );
        assert!(
            !response[check_field].is_null(),
            "message={message} response={response}"
        );
        assert_eq!(autostart_calls, 1);
        assert!(session.is_some());
    }

    // 2. Stale session immediately after Tray quit (`CoreCommand::Shutdown`
    // + user-shutdown marker): clicking "主程序" (`activate`) must drop the
    // dead pipe, autostart Core, and succeed on the first request.
    let server = crate::CoreServer::in_memory().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut session = Some(test_session(HostCore::Remote(client)));

    let mut shutdown_client = CoreIpcClient::connect_addr(addr).unwrap();
    shutdown_client.command(CoreCommand::Shutdown).unwrap();
    drop(shutdown_client);
    worker.join().unwrap().unwrap();

    let mut autostart_calls = 0usize;
    let activated = dispatch_session_message_with_policy(
        &mut session,
        &json!({"op": "activate"}),
        |msg| core_connect_policy_with(msg, true),
        |policy| {
            assert_eq!(policy, CoreConnectPolicy::AllowAutostart);
            autostart_calls += 1;
            in_memory_session()
        },
        |active, msg| active.dispatch(msg),
    );
    assert_eq!(activated["ok"], true, "activated={activated}");
    assert_eq!(activated["activated"], true);
    assert_eq!(activated["stage"], "launching");
    assert_eq!(autostart_calls, 1);
    assert!(session.is_some());
}

#[test]
fn ping_and_set_takeover_settings_roundtrip_popup_quick_download_and_speed_limit_over_ipc() {
    let server = crate::CoreServer::in_memory().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut session = test_session(HostCore::Remote(client));

    // 1. Default settings on `ping`.
    let initial_ping = session.dispatch(&json!({"op": "ping"})).unwrap();
    assert_eq!(initial_ping["ok"], true);
    assert_eq!(initial_ping["takeover_enabled"], true);
    assert_eq!(initial_ping["takeover_minimum_bytes"], 0);
    assert_eq!(initial_ping["quick_download_enabled"], false);
    assert_eq!(initial_ping["speed_limit_enabled"], false);
    assert_eq!(initial_ping["speed_limit_kib"], 0);

    // 2. Enabling `speed_limit_enabled` when `speed_limit_kib == 0` defaults to 1024 KiB/s
    //    and persists `quick_download_enabled` to Core storage.
    let enabled_reply = session
        .dispatch(&json!({
            "op": "set_takeover_settings",
            "enabled": false,
            "minimum_bytes": 4096,
            "quick_download_enabled": true,
            "speed_limit_enabled": true
        }))
        .unwrap();
    assert_eq!(enabled_reply["ok"], true);
    assert_eq!(enabled_reply["takeover_enabled"], false);
    assert_eq!(enabled_reply["takeover_minimum_bytes"], 4096);
    assert_eq!(enabled_reply["quick_download_enabled"], true);
    assert_eq!(enabled_reply["speed_limit_enabled"], true);
    assert_eq!(enabled_reply["speed_limit_kib"], 1024);

    // 3. Explicit custom `speed_limit_kib` updates Core settings cleanly.
    let custom_kib = session
        .dispatch(&json!({
            "op": "set_takeover_settings",
            "speed_limit_kib": 512,
            "speed_limit_enabled": true
        }))
        .unwrap();
    assert_eq!(custom_kib["speed_limit_enabled"], true);
    assert_eq!(custom_kib["speed_limit_kib"], 512);

    // 4. Toggling `speed_limit_enabled` OFF disables throttling in Core while
    //    preserving saved `speed_limit_kib = 512`, and `ping` reflects it.
    let paused_limit = session
        .dispatch(&json!({
            "op": "set_takeover_settings",
            "speed_limit_enabled": false
        }))
        .unwrap();
    assert_eq!(paused_limit["speed_limit_enabled"], false);
    assert_eq!(paused_limit["speed_limit_kib"], 512);
    let core_settings = server.coordinator().settings().unwrap();
    assert!(!core_settings.speed_limit_enabled);
    assert_eq!(core_settings.speed_limit_kib, 512);
    assert!(core_settings.quick_download_enabled);

    let mid_ping = session.dispatch(&json!({"op": "ping"})).unwrap();
    assert_eq!(mid_ping["takeover_enabled"], false);
    assert_eq!(mid_ping["takeover_minimum_bytes"], 4096);
    assert_eq!(mid_ping["quick_download_enabled"], true);
    assert_eq!(mid_ping["speed_limit_enabled"], false);
    assert_eq!(mid_ping["speed_limit_kib"], 512);

    // 5. Toggling `speed_limit_enabled` back ON restores saved `512` KiB/s.
    let resumed_limit = session
        .dispatch(&json!({
            "op": "set_takeover_settings",
            "speed_limit_enabled": true
        }))
        .unwrap();
    assert_eq!(resumed_limit["speed_limit_enabled"], true);
    assert_eq!(resumed_limit["speed_limit_kib"], 512);

    let mut shutdown_client = CoreIpcClient::connect_addr(addr).unwrap();
    shutdown_client.command(CoreCommand::Shutdown).unwrap();
    drop(shutdown_client);
    worker.join().unwrap().unwrap();
}

#[test]
fn parse_offer_and_download_wire_audio_url_and_canonical_resource_key() {
    let video_url = "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/11/22/333-1-30080.m4s?e=ig8&deadline=1730000000&trid=abc&upsig=1111";
    let audio_url = "  https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/11/22/333-1-30280.m4s?e=ig8&deadline=1730000000&trid=abc&upsig=2222  ";
    let mut session = in_memory_session().unwrap();

    let offered = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": video_url,
                "audio_url": audio_url,
                "filename": "bili.mp4",
                "title": "Bili Video",
                "source_page_url": "https://www.bilibili.com/video/BV1xx411c7mD"
            }
        }))
        .unwrap();
    assert_eq!(offered["ok"], true);
    assert_eq!(offered["handoff"]["audio_url"], audio_url.trim());
    assert_eq!(
        offered["handoff"]["resource_key"],
        "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/11/22/333-1-30080.m4s"
    );

    let downloaded = session
        .dispatch(&json!({
            "op": "download",
            "resource": {
                "url": video_url,
                "audio_url": audio_url,
                "filename": "bili-direct.mp4",
                "title": "Bili Direct",
                "source_page_url": "https://www.bilibili.com/video/BV1xx411c7mD"
            }
        }))
        .unwrap();
    assert_eq!(downloaded["ok"], true);
    let specs = session.core.local().store().load_task_specs().unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].1.audio_url, audio_url.trim());
    assert_eq!(
        specs[0].1.resource_key,
        "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/11/22/333-1-30080.m4s"
    );
    assert_eq!(
        specs[0].1.source_page_url,
        "https://www.bilibili.com/video/BV1xx411c7mD"
    );

    // Absent or empty `audio_url` normalizes to empty string.
    for empty_audio in [json!(null), json!(""), json!("   ")] {
        let parsed = parse_offer(
            json!({"url": "https://cdn.test/video.mp4?token=xyz&id=7", "audio_url": empty_audio})
                .as_object()
                .unwrap(),
            false,
        )
        .unwrap();
        assert!(parsed.audio_url.is_empty());
        assert_eq!(parsed.resource_key, "https://cdn.test/video.mp4?id=7");
    }

    // Invalid `audio_url` schemes, control chars, or >4096 chars are rejected.
    for bad_audio in [
        json!("javascript:alert(1)"),
        json!("file:///C:/Windows/win.ini"),
        json!("ftp://cdn.test/audio.m4s"),
        json!("https://cdn.test/audio.m4s\r\n"),
        json!(format!("https://cdn.test/{}", "a".repeat(4090))),
        json!(123),
    ] {
        let err = parse_offer(
            json!({"url": "https://cdn.test/video.m4s", "audio_url": bad_audio})
                .as_object()
                .unwrap(),
            false,
        );
        assert!(err.is_err(), "expected error for bad audio_url={bad_audio}");
    }
}

#[test]
fn offer_local_file_and_recover_offer_autostart_only_when_not_user_shutdown_and_recheck_under_lock()
{
    let source = std::env::temp_dir().join(format!(
        "hls-local-autostart-{}-{}.bin",
        std::process::id(),
        unix_time_ms()
    ));
    let bytes = b"local-autostart-payload";
    std::fs::write(&source, bytes).unwrap();

    for message in [
        json!({
            "op": "offer_local_file",
            "resource": {
                "url": "blob:https://site.test/local-1",
                "local_source_path": source.to_string_lossy(),
                "filename": "local.bin",
                "size": bytes.len(),
                "client_request_id": "local-req-1"
            }
        }),
        json!({
            "op": "recover_offer",
            "resource": {
                "url": "https://cdn.test/recover.bin",
                "filename": "recover.bin",
                "client_request_id": "recover-req-1"
            }
        }),
    ] {
        let mut session: Option<TestSession> = None;
        let mut autostart_calls = 0usize;
        let ok_resp = dispatch_session_message_with_state(
            &mut session,
            &message,
            || false,
            |policy| {
                assert_eq!(policy, CoreConnectPolicy::AllowAutostart);
                autostart_calls += 1;
                in_memory_session()
            },
            |active, msg| active.dispatch(msg),
        );
        assert_eq!(ok_resp["ok"], true, "message={message} resp={ok_resp}");
        assert_eq!(autostart_calls, 1);
    }
    let _ = std::fs::remove_file(source);

    // Concurrent tray shutdown racing before `lock_core_launch()` is entered:
    // non-explicit autostart must abort without calling `start_core`, whereas
    // explicit autostart proceeds cleanly.
    let mut non_explicit_started = false;
    let raced = connect_or_start_core_with(
        false,
        || Err::<u32, String>("pipe missing".into()),
        || true,
        |_| {
            non_explicit_started = true;
            Ok(())
        },
        || Ok(1u32),
    );
    assert!(raced.is_err());
    assert!(!non_explicit_started);

    let mut explicit_started = false;
    let explicit_ok = connect_or_start_core_with(
        true,
        || Err::<u32, String>("pipe missing".into()),
        || true,
        |_| {
            explicit_started = true;
            Ok(())
        },
        || Ok(42u32),
    )
    .unwrap();
    assert!(explicit_started);
    assert_eq!(explicit_ok, 42);

    // Offline passive op without user_shutdown does NOT tag `error_code: "user_shutdown"`.
    let mut offline_session: Option<TestSession> = None;
    let crashed_resp = dispatch_session_message_with_state(
        &mut offline_session,
        &json!({"op": "handoff_status", "handoff_id": "h-missing"}),
        || false,
        |_| Err("Core not running".into()),
        |active, msg| active.dispatch(msg),
    );
    assert_eq!(crashed_resp["code"], "core_unreachable");
    assert_eq!(crashed_resp["transport_error"], true);
    assert!(crashed_resp.get("error_code").is_none());
    assert!(crashed_resp.get("user_shutdown").is_none());
}

#[test]
fn quick_download_enabled_auto_accepts_in_core_unless_duplicate_requires_disambiguation() {
    let server = crate::CoreServer::in_memory().unwrap();
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(".tool-cache/test-tmp")
        .join(format!("host-quick-{}", unix_time_ms()));
    server
        .coordinator()
        .set_setting("download_dir", json!(root))
        .unwrap();
    server
        .coordinator()
        .set_setting(
            "queue_profiles",
            json!([crate::QueueProfile {
                enabled: false,
                ..Default::default()
            }]),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);
    let mut session = test_session(HostCore::Remote(CoreIpcClient::connect_addr(addr).unwrap()));
    let set_resp = session
        .dispatch(&json!({
            "op": "set_takeover_settings",
            "quick_download_enabled": true
        }))
        .unwrap();
    assert_eq!(set_resp["ok"], true);
    assert_eq!(set_resp["quick_download_enabled"], true);

    let first = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/silent-quick.mp4",
                "filename": "silent-quick_file.mp4",
                "size": 4096,
                "client_request_id": "quick-req-1"
            }
        }))
        .unwrap();
    assert_eq!(first["ok"], true, "first={first}");
    assert_eq!(first["handoff"]["status"], "accepted");
    assert_eq!(first["handoff"]["presentation"], "quick_accepted");
    assert_eq!(first["handoff"]["presented"], true);
    assert_eq!(first["handoff"]["presentation_ok"], true);
    assert_eq!(first["handoff"]["presentation_queued"], false);
    let task_id = first["handoff"]["task_id"]
        .as_str()
        .expect("auto-accepted handoff must assign task_id")
        .to_string();
    assert!(!task_id.is_empty());

    // Retrying the same client_request_id returns the same accepted handoff idempotently:
    let retried = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/silent-quick.mp4",
                "filename": "silent-quick_file.mp4",
                "size": 4096,
                "client_request_id": "quick-req-1"
            }
        }))
        .unwrap();
    assert_eq!(retried["handoff"]["status"], "accepted");
    assert_eq!(retried["handoff"]["task_id"], task_id);

    // A distinct offer hitting an active duplicate conflict must NOT silently auto-accept;
    // it must stay "pending" / "queued" so Presenter can disambiguate!
    let dup = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/silent-quick.mp4",
                "filename": "silent-quick_file.mp4",
                "size": 4096,
                "client_request_id": "quick-req-2"
            }
        }))
        .unwrap();
    assert_eq!(dup["ok"], true, "dup={dup}");
    assert_eq!(dup["handoff"]["status"], "pending");
    assert_eq!(dup["handoff"]["presentation"], "queued");
    assert_eq!(dup["handoff"]["presentation_queued"], true);
    assert!(dup["handoff"]["task_id"].is_null());

    let same_target = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://mirror.test/other.mp4",
                "filename": "silent-quick_file.mp4",
                "size": 4096,
                "client_request_id": "quick-req-same-target"
            }
        }))
        .unwrap();
    assert_eq!(same_target["handoff"]["presentation"], "queued");

    for (request_id, filename) in [
        ("quick-req-dash-same-target", "silent-quick_file.mp4"),
        ("quick-req-dash-normalized-target", "silent-quick_file.mpd"),
        ("quick-req-dash-sanitized-target", "silent-quick&file.mpd"),
    ] {
        let same_target = session
            .dispatch(&json!({
                "op": "offer",
                "resource": {
                    "url": "https://cdn.test/silent-quick.mp4",
                    "filename": filename,
                    "resource_kind": "dash",
                    "client_request_id": request_id
                }
            }))
            .unwrap();
        assert_eq!(
            same_target["handoff"]["presentation"], "queued",
            "{same_target}"
        );
    }

    let dash = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/silent-quick.mp4",
                "filename": "silent-quick-dash.mp4",
                "resource_kind": "dash",
                "client_request_id": "quick-req-dash"
            }
        }))
        .unwrap();
    assert_eq!(dash["handoff"]["presentation"], "quick_accepted", "{dash}");
    let dash_task_id = dash["handoff"]["task_id"].as_str().unwrap();
    assert_ne!(dash_task_id, task_id);

    let variant = session
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/silent-quick.mp4",
                "filename": "silent-quick-dash.mp4",
                "resource_kind": "dash",
                "preferred_variant_id": "1080p",
                "client_request_id": "quick-req-dash-variant"
            }
        }))
        .unwrap();
    assert_eq!(
        variant["handoff"]["presentation"], "quick_accepted",
        "{variant}"
    );
    assert_ne!(variant["handoff"]["task_id"], dash_task_id);
    drop(session);
    server.shutdown_and_flush();
    worker.join().unwrap().unwrap();
    if root.exists() {
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn unreachable_response_distinguishes_disconnect_from_user_shutdown() {
    // 1. `core_unreachable_response_with(false)` sets `transport_error: true`,
    //    whereas `core_unreachable_response_with(true)` preserves `user_shutdown` shape.
    let transient = core_unreachable_response_with(false);
    assert_eq!(transient["code"], "core_unreachable");
    assert_eq!(transient["transport_error"], true);
    assert!(transient.get("user_shutdown").is_none());
    assert!(transient.get("error_code").is_none());

    let shutdown = core_unreachable_response_with(true);
    assert_eq!(shutdown["code"], "core_unreachable");
    assert_eq!(shutdown["user_shutdown"], true);
    assert_eq!(shutdown["error_code"], "user_shutdown");
    assert!(shutdown.get("transport_error").is_none());
}

#[test]
fn explicit_offer_local_file_autostarts_core_despite_user_shutdown() {
    let passive = json!({
        "op": "offer_local_file",
        "resource": { "url": "blob:https://site.test/passive" }
    });
    let explicit = json!({
        "op": "offer_local_file",
        "explicit_user_action": true,
        "resource": { "url": "blob:https://site.test/forced" }
    });
    assert!(!is_explicit_autostart_message(&passive));
    assert!(is_explicit_autostart_message(&explicit));
    assert_eq!(
        core_connect_policy_with(&passive, true),
        CoreConnectPolicy::ExistingOnly
    );
    assert_eq!(
        core_connect_policy_with(&explicit, true),
        CoreConnectPolicy::AllowAutostart
    );
}

#[test]
fn stale_pipe_reconnects_and_autostarts_core_on_explicit_media_push_with_idempotent_request_id() {
    // 1. Live Core over TCP is shut down via Tray Exit (`CoreCommand::Shutdown` + user_shutdown=true)
    //    while `NativeHostSession` stays alive holding the stale pipe.
    let server = crate::CoreServer::in_memory().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut session = Some(test_session(HostCore::Remote(client)));

    let mut shutdown_client = CoreIpcClient::connect_addr(addr).unwrap();
    shutdown_client.command(CoreCommand::Shutdown).unwrap();
    drop(shutdown_client);
    worker.join().unwrap().unwrap();

    let mut autostart_calls = 0usize;
    let push_msg = json!({
        "op": "media_push",
        "kind": "cast",
        "request_id": "media-push-explicit-reconnect-1",
        "resource": {
            "url": "https://cdn.test/live.m3u8",
            "title": "Live Cast",
            "referer": "https://site.test/watch"
        }
    });
    let pushed = dispatch_session_message_with_policy(
        &mut session,
        &push_msg,
        |msg| core_connect_policy_with(msg, true),
        |policy| {
            assert_eq!(policy, CoreConnectPolicy::AllowAutostart);
            autostart_calls += 1;
            in_memory_session()
        },
        |active, msg| active.dispatch(msg),
    );
    assert_eq!(pushed["ok"], true, "pushed={pushed}");
    assert_eq!(pushed["id"], "media-push-explicit-reconnect-1");
    assert_eq!(pushed["status"], "pending");
    assert_eq!(autostart_calls, 1);

    // 2. Re-sending the same `request_id` returns the already-admitted push idempotently
    //    instead of creating a duplicate push or failing with overlap rejection!
    let retried = session.as_mut().unwrap().dispatch(&push_msg).unwrap();
    assert_eq!(retried["ok"], true);
    assert_eq!(retried["id"], "media-push-explicit-reconnect-1");
    assert_eq!(retried["status"], "pending");
}

#[test]
fn workbench_status_propagates_pipe_transport_error_so_stale_session_retries_once() {
    let server1 = crate::CoreServer::in_memory().unwrap();
    let listener1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let worker1 = server1.serve(listener1);
    let client1 = CoreIpcClient::connect_addr(addr1).unwrap();
    let mut session = Some(test_session(HostCore::Remote(client1)));

    let mut shutdown1 = CoreIpcClient::connect_addr(addr1).unwrap();
    shutdown1.command(CoreCommand::Shutdown).unwrap();
    drop(shutdown1);
    worker1.join().unwrap().unwrap();

    let mut replacement = in_memory_session().unwrap();
    replacement
        .core
        .handle(CoreCommand::UiReady {
            launch_id: "launch-after-restart".into(),
            surface: "main".into(),
        })
        .unwrap();
    let mut replacement_opt = Some(replacement);
    let mut reconnects = 0usize;

    let status = dispatch_session_message_with_policy(
        &mut session,
        &json!({
            "op": "workbench_status",
            "launch_id": "launch-after-restart",
            "since_sequence": 0,
            "wait_ms": 0
        }),
        |msg| core_connect_policy_with(msg, false),
        |policy| {
            assert_eq!(policy, CoreConnectPolicy::ExistingOnly);
            reconnects += 1;
            Ok(replacement_opt.take().unwrap())
        },
        |active, msg| active.dispatch(msg),
    );
    assert_eq!(status["ok"], true, "status={status}");
    assert_eq!(status["ready"], true);
    assert_eq!(reconnects, 1);
}

#[test]
fn quick_accepted_handoff_best_effort_wakes_background_presenter_while_headless_tests_stay_guarded()
{
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    // 1. Verify classification of handoff presenter wake needs.
    let base_handoff = Handoff {
        id: "h-wake-test".into(),
        offer: crate::ResourceOffer {
            url: "https://cdn.test/archive.zip".into(),
            ..Default::default()
        },
        filename: "archive.zip".into(),
        title: String::new(),
        mime_type: String::new(),
        size: 1024,
        status: "pending".into(),
        presentation: "queued".into(),
        task_id: None,
        created_at_ms: 1,
        request_id: String::new(),
        suppression: None,
    };
    assert_eq!(
        handoff_presenter_spawn_need(&base_handoff),
        PresenterSpawnNeed::RequiredConfirm
    );
    let mut quick_with_task = base_handoff.clone();
    quick_with_task.status = "accepted".into();
    quick_with_task.presentation = "quick_accepted".into();
    quick_with_task.task_id = Some("task-quick-1".into());
    assert_eq!(
        handoff_presenter_spawn_need(&quick_with_task),
        PresenterSpawnNeed::BestEffortHud
    );
    let mut quick_without_task = quick_with_task.clone();
    quick_without_task.task_id = None;
    assert_eq!(
        handoff_presenter_spawn_need(&quick_without_task),
        PresenterSpawnNeed::None
    );
    let mut normal_accepted = quick_with_task;
    normal_accepted.presentation = "presented".into();
    assert_eq!(
        handoff_presenter_spawn_need(&normal_accepted),
        PresenterSpawnNeed::None
    );

    // 2. Headless unit test guard: the test backend never spawns a Presenter unless a waker is installed,
    //    so automated test runs never spawn GUI windows.
    let server = crate::CoreServer::in_memory().unwrap();
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(".tool-cache/test-tmp")
        .join(format!("host-hud-{}", unix_time_ms()));
    server
        .coordinator()
        .set_setting("download_dir", json!(root))
        .unwrap();
    server
        .coordinator()
        .set_setting(
            "queue_profiles",
            json!([crate::QueueProfile {
                enabled: false,
                ..Default::default()
            }]),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = server.serve(listener);
    let client = CoreIpcClient::connect_addr(addr).unwrap();
    let mut remote_session = test_session(HostCore::Remote(client));
    assert!(remote_session.core.wake_presenter().is_none());
    drop(remote_session);

    // 3. `quick_download_enabled = true` wakes background Presenter on `offer` and idempotent retry,
    //    and does NOT fail the already-created task if Presenter wake errors!
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_spy = Arc::clone(&wakes);
    let mut session = test_session(HostCore::Remote(CoreIpcClient::connect_addr(addr).unwrap()))
        .with_presenter_waker(move || {
            let count = wakes_spy.fetch_add(1, Ordering::SeqCst) + 1;
            if count == 2 {
                Err("simulated missing presenter binary".into())
            } else {
                Ok(())
            }
        });
    session
        .dispatch(&json!({
            "op": "set_takeover_settings",
            "quick_download_enabled": true
        }))
        .unwrap();

    let quick_req = json!({
        "op": "offer",
        "resource": {
            "url": "https://cdn.test/hud-wake.mp4",
            "filename": "hud-wake.mp4",
            "size": 8192,
            "client_request_id": "quick-hud-wake-1"
        }
    });
    let admitted = session.dispatch(&quick_req).unwrap();
    assert_eq!(admitted["ok"], true);
    assert_eq!(admitted["handoff"]["status"], "accepted");
    assert_eq!(admitted["handoff"]["presentation"], "quick_accepted");
    assert!(admitted["handoff"]["task_id"].as_str().is_some());
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "quick_accepted offer must wake background Presenter HUD"
    );

    // Retrying the same client_request_id (where waker returns Err on call #2) still succeeds best-effort!
    let retried = session.dispatch(&quick_req).unwrap();
    assert_eq!(retried["ok"], true);
    assert_eq!(retried["handoff"]["status"], "accepted");
    assert_eq!(retried["handoff"]["presentation"], "quick_accepted");
    assert_eq!(wakes.load(Ordering::SeqCst), 2);

    // 4. By contrast, a `pending` offer requiring ConfirmWindow propagates Presenter spawn failure.
    let mut failing_pending = in_memory_session()
        .unwrap()
        .with_presenter_waker(|| Err("找不到下载确认组件".into()));
    let err = failing_pending
        .dispatch(&json!({
            "op": "offer",
            "resource": {
                "url": "https://cdn.test/needs-confirm.mp4",
                "filename": "needs-confirm.mp4",
                "client_request_id": "pending-confirm-fail-1"
            }
        }))
        .unwrap_err();
    assert!(err.contains("找不到下载确认组件"), "err={err}");
    drop(session);
    server.shutdown_and_flush();
    worker.join().unwrap().unwrap();
    if root.exists() {
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn media_push_retries_open_workbench_after_transient_failure_without_dropping_pending_request() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    // Case 1: First `open_workbench` fails on initial media_push; subsequent new click
    // hits Core's active-pending rejection, resolves back to the original pending ID,
    // retries `open_workbench` (now succeeding), and preserves original credentials.
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_spy = Arc::clone(&attempts);
    let mut session = in_memory_session().unwrap().with_workbench_opener(move || {
        let n = attempts_spy.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            Err("spawn:无法启动桌面工作台".into())
        } else {
            Ok(())
        }
    });

    let first = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "cast",
            "request_id": "media-push-wake-retry-1",
            "resource": {
                "url": "https://cdn.test/stream.m3u8",
                "title": "Retry Stream",
                "cookie": "session=secret-token",
                "referer": "https://site.test/play"
            }
        }))
        .unwrap();
    assert_eq!(first["ok"], true, "first={first}");
    assert_eq!(first["id"], "media-push-wake-retry-1");
    assert_eq!(first["status"], "pending");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        session.media_push_ui_request_id, None,
        "failed open_workbench must not cache dedup request_id"
    );

    let stored_before = session
        .core
        .local()
        .store()
        .query_handoffs(Some("media-push-wake-retry-1"), None, false)
        .unwrap();
    assert_eq!(stored_before.len(), 1);
    let stored_req: MediaPushRequest = serde_json::from_str(&stored_before[0]).unwrap();
    let cred_ref = stored_req
        .credential_ref
        .clone()
        .expect("pending push must retain browser credential_ref");
    assert!(
        session
            .core
            .local()
            .store()
            .load_credential(&cred_ref)
            .unwrap()
            .is_some(),
        "failed workbench open must not delete persisted credential"
    );

    // User clicks cast again with a new request_id in the same Host session:
    // Core rejects the overlapping ID, Host finds original pending ID, and retries open_workbench!
    let second = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "cast",
            "request_id": "media-push-wake-retry-2",
            "resource": {
                "url": "https://cdn.test/stream2.m3u8",
                "title": "Second Click"
            }
        }))
        .unwrap();
    assert_eq!(second["ok"], true, "second={second}");
    assert_eq!(second["status"], "failed");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "second trigger must retry waking workbench for original pending request"
    );
    assert_eq!(
        session.media_push_ui_request_id.as_deref(),
        Some("media-push-wake-retry-1")
    );
    // Original pending request and its credential remain intact.
    assert!(session
        .core
        .local()
        .store()
        .load_credential(&cred_ref)
        .unwrap()
        .is_some());

    // Once `open_workbench` succeeded for `media-push-wake-retry-1`, further retries deduplicate.
    let third = session
        .dispatch(&json!({
            "op": "media_push",
            "kind": "cast",
            "request_id": "media-push-wake-retry-1",
            "resource": {
                "url": "https://cdn.test/stream.m3u8",
                "title": "Retry Stream"
            }
        }))
        .unwrap();
    assert_eq!(third["ok"], true);
    assert_eq!(third["id"], "media-push-wake-retry-1");
    assert_eq!(third["status"], "pending");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "dedup must suppress redundant wake after open_workbench succeeded"
    );

    // Case 2: Same-request_id idempotent retry after initial failure also retries waking UI
    // without creating a duplicate pending request.
    let same_id_attempts = Arc::new(AtomicUsize::new(0));
    let same_id_spy = Arc::clone(&same_id_attempts);
    let mut session2 = in_memory_session().unwrap().with_workbench_opener(move || {
        let n = same_id_spy.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            Err("spawn:transient failure".into())
        } else {
            Ok(())
        }
    });
    let push_msg = json!({
        "op": "media_push",
        "kind": "tvbox",
        "request_id": "media-push-same-id-1",
        "resource": {
            "url": "https://cdn.test/tv.m3u8",
            "title": "TV Stream"
        }
    });
    let r1 = session2.dispatch(&push_msg).unwrap();
    assert_eq!(r1["status"], "pending");
    assert_eq!(same_id_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(session2.media_push_ui_request_id, None);

    let r2 = session2.dispatch(&push_msg).unwrap();
    assert_eq!(r2["id"], "media-push-same-id-1");
    assert_eq!(r2["status"], "pending");
    assert_eq!(same_id_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        session2.media_push_ui_request_id.as_deref(),
        Some("media-push-same-id-1")
    );
    let all_pending = session2
        .core
        .local()
        .store()
        .query_handoffs(None, None, true)
        .unwrap();
    assert_eq!(all_pending.len(), 1, "must not duplicate pending request");
}
