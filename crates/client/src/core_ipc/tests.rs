use super::*;
use crate::EventEnvelope;
use crate::{CoreCommand, ResourceKind, TaskSpec};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

#[test]
fn shutdown_reply_is_flushed_before_stop_becomes_visible() {
    struct Reply<'a>(&'a AtomicBool, bool);
    impl Write for Reply<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            assert!(!self.0.load(Ordering::SeqCst));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            assert!(!self.0.load(Ordering::SeqCst));
            self.1 = true;
            Ok(())
        }
    }
    let stop = AtomicBool::new(false);
    let mut reply = Reply(&stop, false);
    dispatch_and_reply(
        &mut reply,
        CorePipeRequest::Command {
            request_id: 1,
            command: CoreCommand::Shutdown,
        },
        &|_| CorePipeResponse::Events {
            request_id: 1,
            events: vec![],
        },
        &stop,
    )
    .unwrap();
    assert!(reply.1 && stop.load(Ordering::SeqCst));
}

#[test]
fn task_pages_reconcile_concurrent_deletion_and_reject_older_row_events() {
    use hls_protocol::{CoreEvent, EventBatch, TaskPage, TaskSnapshot};
    let task = |id: &str, title: &str| TaskSnapshot {
        task_id: id.into(),
        title: title.into(),
        ..Default::default()
    };
    let replies = vec![
        CorePipeResponse::TaskPage {
            request_id: 1,
            page: TaskPage {
                tasks: vec![task("task-a", "before")],
                next: Some("task-a".into()),
                sequence: 10,
                browser_connected: false,
            },
        },
        CorePipeResponse::TaskPage {
            request_id: 1,
            page: TaskPage {
                tasks: vec![task("task-b", "new page")],
                next: None,
                sequence: 15,
                browser_connected: false,
            },
        },
        CorePipeResponse::EventBatch {
            request_id: 1,
            batch: EventBatch {
                latest_sequence: 15,
                resync_required: false,
                events: vec![
                    EventEnvelope {
                        sequence: 11,
                        event: CoreEvent::TaskUpdated {
                            snapshot: task("task-a", "updated"),
                        },
                    },
                    EventEnvelope {
                        sequence: 12,
                        event: CoreEvent::TaskUpdated {
                            snapshot: task("task-b", "old event"),
                        },
                    },
                    EventEnvelope {
                        sequence: 13,
                        event: CoreEvent::TaskDeleted {
                            task_id: "task-c".into(),
                        },
                    },
                    EventEnvelope {
                        sequence: 14,
                        event: CoreEvent::TaskCreated {
                            snapshot: task("task-0", "created behind cursor"),
                        },
                    },
                    EventEnvelope {
                        sequence: 15,
                        event: CoreEvent::TaskDeleted {
                            task_id: "task-a".into(),
                        },
                    },
                ],
            },
        },
    ];
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        assert_eq!(
            read_message::<CorePipeRequest>(&mut stream).unwrap(),
            Some(hello_request())
        );
        write_message(
            &mut stream,
            &CorePipeResponse::Hello {
                protocol: V7_PROTOCOL_NAME.into(),
                version: V7_PROTOCOL_VERSION,
                pid: 1,
            },
        )
        .unwrap();
        for reply in replies {
            assert!(read_message::<CorePipeRequest>(&mut stream)
                .unwrap()
                .is_some());
            write_message(&mut stream, &reply).unwrap();
        }
    });
    let mut client = CoreIpcClient::connect_addr(addr).unwrap();
    let (tasks, sequence) = client.paged_snapshot_state().unwrap();
    assert_eq!(sequence, 15);
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].task_id, "task-0");
    assert_eq!(tasks[1].title, "new page");
    server.join().unwrap();
}

#[test]
fn pipe_frame_roundtrip_preserves_versioned_command() {
    let request = CorePipeRequest::Command {
        request_id: 7,
        command: CoreCommand::CreateTask {
            spec: TaskSpec {
                url: "https://example.test/file.bin".into(),
                resource_kind: ResourceKind::File,
                title: "File".into(),
                filename: "file.bin".into(),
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
            },
        },
    };
    let decoded: CorePipeRequest = decode_message(&encode_message(&request).unwrap()).unwrap();
    assert_eq!(decoded, request);
}

#[test]
fn delete_credential_request_roundtrip_preserves_identity() {
    let request = CorePipeRequest::DeleteCredential {
        request_id: 11,
        credential_ref: "cred-owned".into(),
    };
    let decoded: CorePipeRequest = decode_message(&encode_message(&request).unwrap()).unwrap();
    assert_eq!(decoded, request);
}

#[test]
fn hello_uses_the_v7_protocol_identity() {
    assert_eq!(
        hello_request(),
        CorePipeRequest::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
        }
    );
}

#[test]
fn core_bind_accepts_only_loopback_ipv4_and_ipv6() {
    assert_eq!(
        parse_core_bind(None).unwrap(),
        std::net::SocketAddr::from(([127, 0, 0, 1], V7_TCP_PORT))
    );
    for raw in ["127.0.0.1:18765", "127.42.0.9:4567", "[::1]:18765"] {
        let addr = parse_core_bind(Some(raw)).unwrap();
        assert!(addr.ip().is_loopback(), "expected loopback: {raw}");
    }
}

#[test]
fn core_bind_rejects_wildcard_lan_and_public_addresses() {
    for raw in [
        "0.0.0.0:18765",
        "[::]:18765",
        "192.168.1.25:18765",
        "10.0.0.25:18765",
        "203.0.113.7:18765",
        "[2001:db8::7]:18765",
    ] {
        let error = parse_core_bind(Some(raw)).unwrap_err();
        assert!(
            error.contains("loopback"),
            "unexpected error for {raw}: {error}"
        );
    }
    assert!(parse_core_bind(Some("not-an-address")).is_err());
}

#[test]
fn prebound_non_loopback_listener_is_rejected_at_server_boundary() {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    assert!(!listener.local_addr().unwrap().ip().is_loopback());
    let stop = Arc::new(AtomicBool::new(true));
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|_| CorePipeResponse::Error {
            request_id: None,
            code: "test".into(),
            message: "test".into(),
        });
    let error = serve_tcp_listener(listener, stop, handler).unwrap_err();
    assert!(error.contains("loopback"), "unexpected error: {error}");
}

#[cfg(windows)]
#[test]
fn windows_tcp_loopback_is_opt_in() {
    assert!(!tcp_loopback_enabled());
}

#[test]
fn hello_handshake_timeout_gives_opened_pipes_bounded_headroom() {
    assert_eq!(
        hello_handshake_timeout(Duration::from_millis(10)),
        Duration::from_millis(1_500)
    );
    assert_eq!(
        hello_handshake_timeout(Duration::from_millis(25)),
        Duration::from_millis(1_500)
    );
    assert_eq!(
        hello_handshake_timeout(Duration::from_millis(2_500)),
        Duration::from_millis(2_500)
    );
    assert_eq!(
        hello_handshake_timeout(Duration::from_secs(10)),
        Duration::from_millis(5_000)
    );
}

#[cfg(windows)]
#[test]
fn connect_pipe_timeout_completes_hello_when_server_is_busy_past_open_budget() {
    let pipe_name = format!(
        r"\\.\pipe\HLSDownloader.v7.hello-budget-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let server = Arc::new(NamedPipeServer::new(pipe_name.clone()));
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_worker = {
        let server = Arc::clone(&server);
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            server.serve_loop_with_ready(
                stop,
                Arc::new(|request| match request {
                    CorePipeRequest::Hello { .. } => {
                        // Exceeds both a 25ms probe budget and the old 50ms floor.
                        thread::sleep(Duration::from_millis(150));
                        CorePipeResponse::Hello {
                            protocol: V7_PROTOCOL_NAME.into(),
                            version: V7_PROTOCOL_VERSION,
                            pid: std::process::id(),
                        }
                    }
                    other => CorePipeResponse::Error {
                        request_id: other.request_id(),
                        code: "unexpected".into(),
                        message: format!("{other:?}"),
                    },
                }),
                ready_tx,
            )
        })
    };
    ready_rx.recv().unwrap().unwrap();

    let client = CoreIpcClient::connect_pipe_timeout(&pipe_name, 25);
    assert!(
        client.is_ok(),
        "expected opened pipe to finish Hello within dedicated handshake budget: {:?}",
        client.err()
    );
    drop(client);
    server.signal_stop();
    stop.store(true, Ordering::SeqCst);
    server_worker.join().unwrap().unwrap();
}

#[test]
fn adversarial_pipe_frame_rejects_oversize_and_truncated() {
    let huge = (V7_PIPE_MAX_FRAME as u32 + 1).to_le_bytes();
    let mut frame = huge.to_vec();
    frame.extend_from_slice(&[0u8; 8]);
    let err = decode_message::<CorePipeRequest>(&frame).unwrap_err();
    assert!(err.contains("invalid length") || err.contains("too large"));
    assert!(decode_message::<CorePipeRequest>(&[1, 0]).is_err());
    let hello = encode_message(&hello_request()).unwrap();
    let decoded: CorePipeRequest = decode_message(&hello).unwrap();
    assert_eq!(decoded, hello_request());
}

#[test]
fn adversarial_pipe_frame_rejects_valid_frame_with_unparseable_payload() {
    // 帧头合法、载荷不是 CorePipeRequest：第九十轮记录过 handle_stream 用 `?`
    // 传播这个错误、于是**关掉连接**而不是回一条错误帧。这里把"分类为解析错误"
    // 钉住，让将来改动传输层时不会悄悄把它变成别的东西。
    let payload = br#"{"type":"command","request_id":1,"command":{"kind":"nope"}}"#;
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    let err = decode_message::<CorePipeRequest>(&frame).unwrap_err();
    assert!(err.contains("JSON invalid"), "unexpected error: {err}");

    // 载荷不是对象而是合法 JSON 的其它类型，同样必须被分类成解析错误。
    let payload = b"1234";
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    assert!(decode_message::<CorePipeRequest>(&frame).is_err());

    // 空载荷与仅空白载荷：长度合法但没有任何 JSON；带尾随字节的帧必须被拒绝。
    let mut frame = 0u32.to_le_bytes().to_vec();
    let err = decode_message::<CorePipeRequest>(&frame).unwrap_err();
    assert!(err.contains("JSON invalid"), "unexpected error: {err}");
    let mut blank_frame = 1u32.to_le_bytes().to_vec();
    blank_frame.extend_from_slice(b" ");
    let err = decode_message::<CorePipeRequest>(&blank_frame).unwrap_err();
    assert!(err.contains("JSON invalid"), "unexpected error: {err}");
    frame.extend_from_slice(b" ");
    let err = decode_message::<CorePipeRequest>(&frame).unwrap_err();
    assert!(err.contains("invalid length"), "unexpected error: {err}");
}

// 第五轮发现 6 的回归。这三个"写入类"方法原来用 `_ => Ok(())` 兜底：对端换了构建、
// 回了别的形状（Value、Hello、残缺的 Credential），上层只看到"保存成功"。设置其实没
// 落库而 UI 不报错，用户会以为偏好已经生效。样本走和真实管线同一条 serde 路径。
fn response(json: &str) -> CorePipeResponse {
    serde_json::from_str(json).expect("fixture must be a valid CorePipeResponse")
}

fn error_response() -> CorePipeResponse {
    response(
        r#"{"type":"error","request_id":1,"code":"setting_failed","message":"database is locked"}"#,
    )
}

#[test]
fn store_setting_accepts_only_settings_and_events() {
    let ok = response(
        r#"{"type":"settings","request_id":1,"takeover_enabled":false,"takeover_minimum_bytes":0,"legal_accepted":true,"speed_limit_kib":0}"#,
    );
    assert!(store_setting_response(ok).is_ok());
    let events = response(r#"{"type":"events","request_id":1,"events":[]}"#);
    assert!(store_setting_response(events).is_ok());

    // 对端错误必须原样带到上层，不能被包成"意外应答"。
    assert_eq!(
        store_setting_response(error_response()).unwrap_err(),
        "database is locked"
    );

    for json in [
        r#"{"type":"hello","protocol":"hls-downloader-v7-core","version":1,"pid":1}"#,
        r#"{"type":"credential","request_id":1,"protected_blob":"blob"}"#,
        r#"{"type":"handoffs","request_id":1,"items":[]}"#,
    ] {
        let err = store_setting_response(response(json)).unwrap_err();
        assert!(
            err.starts_with("unexpected store-setting response"),
            "unexpected message: {err}"
        );
    }
}

#[test]
fn store_credential_requires_a_protected_blob() {
    let ok = response(r#"{"type":"credential","request_id":1,"protected_blob":"blob"}"#);
    assert!(store_credential_response(ok).is_ok());
    assert_eq!(
        store_credential_response(error_response()).unwrap_err(),
        "database is locked"
    );

    // 没有 protected_blob 说明凭据没写进凭据库；换了形状同样不算保存成功。
    for json in [
        r#"{"type":"credential","request_id":1,"protected_blob":null}"#,
        r#"{"type":"settings","request_id":1,"takeover_enabled":false,"takeover_minimum_bytes":0,"legal_accepted":true,"speed_limit_kib":0}"#,
    ] {
        let err = store_credential_response(response(json)).unwrap_err();
        assert!(
            err.starts_with("unexpected store-credential response"),
            "unexpected message: {err}"
        );
    }
}

#[test]
fn save_handoff_accepts_only_handoffs() {
    let ok = response(r#"{"type":"handoffs","request_id":1,"items":[]}"#);
    assert!(save_handoff_response(ok).is_ok());
    assert_eq!(
        save_handoff_response(error_response()).unwrap_err(),
        "database is locked"
    );

    for json in [
        r#"{"type":"hello","protocol":"hls-downloader-v7-core","version":1,"pid":1}"#,
        r#"{"type":"credential","request_id":1,"protected_blob":"blob"}"#,
    ] {
        let err = save_handoff_response(response(json)).unwrap_err();
        assert!(
            err.starts_with("unexpected save-handoff response"),
            "unexpected message: {err}"
        );
    }
}

/// 第五轮发现 5：framing 违规以前只是把连接关掉，客户端看到"对端没动静"，
/// 分不清是对端崩了还是自己发的东西对端不认。现在对端必须在收连接之前回一条
/// protocol_violation 错误帧。
#[test]
fn a_framing_violation_answers_with_a_protocol_violation_frame() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let handler = |_request: CorePipeRequest| CorePipeResponse::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
            pid: 0,
        };
        // 两条连接：一条发能解析但语义不对的载荷，一条发超长帧头。
        let unparseable = handle_stream(
            listener.accept().unwrap().0,
            &handler,
            &AtomicBool::new(false),
        );
        let oversize = handle_stream(
            listener.accept().unwrap().0,
            &handler,
            &AtomicBool::new(false),
        );
        (unparseable, oversize)
    });

    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    // 正常路径不能被改坏。
    write_message(&mut client, &hello_request()).unwrap();
    match read_message::<CorePipeResponse>(&mut client)
        .unwrap()
        .unwrap()
    {
        CorePipeResponse::Hello { version, .. } => assert_eq!(version, V7_PROTOCOL_VERSION),
        other => panic!("expected hello, got {other:?}"),
    }

    // 帧头合法、载荷不是 CorePipeRequest。
    let payload = b"1234";
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    client.write_all(&frame).unwrap();
    match read_message::<CorePipeResponse>(&mut client)
        .unwrap()
        .unwrap()
    {
        CorePipeResponse::Error { code, message, .. } => {
            assert_eq!(code, "protocol_violation");
            assert!(
                message.contains("JSON invalid"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected a protocol violation frame, got {other:?}"),
    }
    // 错误帧之后是对端直接收连接：干净的 EOF，而不是又一条沉默。
    assert!(matches!(
        read_message::<CorePipeResponse>(&mut client),
        Ok(None)
    ));
    drop(client);

    // 超长帧：帧头就过不了，同样要报成协议违规。
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut frame = (V7_PIPE_MAX_FRAME as u32 + 1).to_le_bytes().to_vec();
    frame.extend_from_slice(&[0u8; 8]);
    client.write_all(&frame).unwrap();
    match read_message::<CorePipeResponse>(&mut client)
        .unwrap()
        .unwrap()
    {
        CorePipeResponse::Error { code, message, .. } => {
            assert_eq!(code, "protocol_violation");
            assert!(
                message.contains("too large"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected a protocol violation frame, got {other:?}"),
    }
    drop(client);

    let (unparseable, oversize) = server.join().unwrap();
    assert!(
        unparseable.is_err(),
        "handle_stream must still report the violation: {unparseable:?}"
    );
    assert!(
        oversize.is_err(),
        "handle_stream must still report the violation: {oversize:?}"
    );
}

/// 命名管道才是产品 IPC（TCP 环回是 opt-in，见 windows_tcp_loopback_is_opt_in），
/// 所以这条路径上的 framing 违规也必须报成 protocol_violation，而不是让客户端把
/// "连接消失"当成对端崩溃。
#[cfg(windows)]
#[test]
fn a_pipe_framing_violation_answers_with_a_protocol_violation_frame() {
    let name = format!(
        r"\\.\pipe\HLSDownloader.v7.t{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|_request: CorePipeRequest| CorePipeResponse::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
            pid: 0,
        });
    let serve_name = name.clone();
    let serve_stop = Arc::clone(&stop);
    let serve_handler = Arc::clone(&handler);
    thread::spawn(move || {
        let _ = NamedPipeServer::new(serve_name).serve_loop(serve_stop, serve_handler);
    });

    // serve_loop 的管道实例是异步建的，照 core_server 的测试那样轮询等到它出现。
    let mut client = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(pipe) = NamedPipeClient::connect(&name, 100) {
            client = Some(pipe);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut client = client.expect("the serve_loop instance never appeared");
    write_message(&mut client, &hello_request()).unwrap();
    match read_message::<CorePipeResponse>(&mut client)
        .unwrap()
        .unwrap()
    {
        CorePipeResponse::Hello { version, .. } => assert_eq!(version, V7_PROTOCOL_VERSION),
        other => panic!("expected hello, got {other:?}"),
    }

    // 帧头合法、载荷不是 CorePipeRequest。
    let payload = b"1234";
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    client.write_all(&frame).unwrap();
    match read_message::<CorePipeResponse>(&mut client)
        .unwrap()
        .unwrap()
    {
        CorePipeResponse::Error { code, message, .. } => {
            assert_eq!(code, "protocol_violation");
            assert!(
                message.contains("JSON invalid"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected a protocol violation frame, got {other:?}"),
    }

    stop.store(true, Ordering::SeqCst);
}

#[cfg(windows)]
#[test]
fn serve_loop_with_ready_answers_framing_violations_with_protocol_violation_frame() {
    let name = format!(
        r"\\.\pipe\HLSDownloader.v7.r{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|_request: CorePipeRequest| CorePipeResponse::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
            pid: 0,
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let serve_name = name.clone();
    let serve_stop = Arc::clone(&stop);
    let serve_handler = Arc::clone(&handler);
    thread::spawn(move || {
        let _ = NamedPipeServer::new(serve_name).serve_loop_with_ready(
            serve_stop,
            serve_handler,
            ready_tx,
        );
    });
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ready signal timed out")
        .expect("ready signal failed");

    for round in 0..2 {
        let mut client = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(pipe) = NamedPipeClient::connect(&name, 100) {
                client = Some(pipe);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let mut client = client
            .unwrap_or_else(|| panic!("serve_loop_with_ready connection {round} never appeared"));
        let payload = b"1234";
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(payload);
        client.write_all(&frame).unwrap();
        match read_message::<CorePipeResponse>(&mut client)
            .unwrap()
            .unwrap()
        {
            CorePipeResponse::Error { code, message, .. } => {
                assert_eq!(code, "protocol_violation");
                assert!(
                    message.contains("JSON invalid"),
                    "unexpected message on round {round}: {message}"
                );
            }
            other => panic!("expected protocol violation on round {round}, got {other:?}"),
        }
    }

    stop.store(true, Ordering::SeqCst);
}

#[cfg(windows)]
#[test]
fn competing_pipe_clients_connect_within_their_deadline() {
    let name = format!(r"\\.\pipe\HLSDownloader.contention.{}", std::process::id());
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|_| CorePipeResponse::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
            pid: 0,
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_stop = Arc::clone(&stop);
    let server_name = name.clone();
    let server = thread::spawn(move || {
        NamedPipeServer::new(server_name).serve_loop_with_ready(server_stop, handler, ready_tx)
    });
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let clients: Vec<_> = (0..16)
        .map(|_| {
            let name = name.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut errors = Vec::new();
                for _ in 0..8 {
                    barrier.wait();
                    let result = NamedPipeClient::connect(&name, 2_000)
                        .and_then(|mut client| client.request(&hello_request()));
                    if let Err(error) = result {
                        errors.push(error);
                    }
                }
                errors
            })
        })
        .collect();
    let errors: Vec<_> = clients
        .into_iter()
        .flat_map(|client| client.join().unwrap())
        .collect();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap().unwrap();
    assert!(
        errors.is_empty(),
        "competing connections failed: {errors:?}"
    );
    let missing = format!("{name}.missing");
    let started = std::time::Instant::now();
    assert!(NamedPipeClient::connect(&missing, 40).is_err());
    assert!(started.elapsed() >= Duration::from_millis(40));
}

#[test]
fn short_probe_to_absent_core_respects_its_deadline() {
    // 端口先占用再释放，确保没有 Core 在监听。
    let addr = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let started = std::time::Instant::now();
    let result = CoreIpcClient::connect_addr_timeout(addr, Duration::from_millis(300));
    assert!(result.is_err());
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "probe took {:?}",
        started.elapsed()
    );
}

#[cfg(windows)]
fn unique_test_pipe_name(tag: &str) -> String {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!(
        r"\\.\pipe\HLSDownloader.s3c.{tag}.{}.{}.{}",
        std::process::id(),
        id,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[cfg(windows)]
#[test]
fn overlapped_named_pipe_roundtrip_latency_has_no_polling_delay() {
    let name = unique_test_pipe_name("latency");
    let stop = Arc::new(AtomicBool::new(false));
    let server = NamedPipeServer::new(name.clone());
    let stop_handle = server.stop_handle();
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|request| match request {
            CorePipeRequest::Hello { .. } => CorePipeResponse::Hello {
                protocol: V7_PROTOCOL_NAME.into(),
                version: V7_PROTOCOL_VERSION,
                pid: std::process::id(),
            },
            CorePipeRequest::Command { request_id, .. } => CorePipeResponse::Events {
                request_id,
                events: Vec::new(),
            },
            other => CorePipeResponse::Error {
                request_id: None,
                code: "unexpected".into(),
                message: format!("unexpected request: {other:?}"),
            },
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_stop = Arc::clone(&stop);
    let worker =
        thread::spawn(move || server.serve_loop_with_ready(server_stop, handler, ready_tx));
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ready timed out")
        .expect("ready failed");

    let mut client = CoreIpcClient::connect_pipe(&name).expect("connect_pipe failed");
    let started = Instant::now();
    let mut samples = Vec::with_capacity(20);
    for _ in 0..20 {
        let call_start = Instant::now();
        let events = client.command(CoreCommand::Ping).expect("ping failed");
        assert!(events.is_empty());
        samples.push(call_start.elapsed());
    }
    let total = started.elapsed();
    samples.sort_unstable();
    let avg_ms = total.as_secs_f64() * 1000.0 / 20.0;
    let max_ms = samples.last().copied().unwrap_or_default().as_secs_f64() * 1000.0;
    println!(
        "overlapped_named_pipe_20_roundtrips total_ms={:.3} avg_ms={:.3} max_ms={:.3}",
        total.as_secs_f64() * 1000.0,
        avg_ms,
        max_ms
    );
    assert!(
        total < Duration::from_millis(200),
        "20 sequential named-pipe round-trips took {total:?} (expected < 200ms without 10ms polling); samples={samples:?}"
    );

    drop(client);
    stop.store(true, Ordering::SeqCst);
    stop_handle.signal();
    worker.join().unwrap().unwrap();
}

#[cfg(windows)]
#[test]
fn overlapped_named_pipe_shutdown_wakes_idle_accept_promptly() {
    // Case 1: Stop event handle wakes an idle ConnectNamedPipe immediately.
    {
        let name = unique_test_pipe_name("stop-event");
        let stop = Arc::new(AtomicBool::new(false));
        let server = NamedPipeServer::new(name);
        let stop_handle = server.stop_handle();
        let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
            Arc::new(|_| CorePipeResponse::Hello {
                protocol: V7_PROTOCOL_NAME.into(),
                version: V7_PROTOCOL_VERSION,
                pid: std::process::id(),
            });
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let server_stop = Arc::clone(&stop);
        let worker =
            thread::spawn(move || server.serve_loop_with_ready(server_stop, handler, ready_tx));
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ready timed out")
            .expect("ready failed");

        // Allow ConnectNamedPipe to enter its kernel wait state.
        thread::sleep(Duration::from_millis(20));

        let started = Instant::now();
        stop.store(true, Ordering::SeqCst);
        stop_handle.signal();
        worker.join().unwrap().unwrap();
        let elapsed = started.elapsed();
        println!(
            "overlapped_named_pipe_stop_event_wake_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "stop_handle.signal() took {elapsed:?} to wake idle ConnectNamedPipe"
        );
    }

    // Case 2: Legacy AtomicBool-only stop still wakes idle ConnectNamedPipe promptly.
    {
        let name = unique_test_pipe_name("stop-flag");
        let stop = Arc::new(AtomicBool::new(false));
        let server = NamedPipeServer::new(name);
        let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
            Arc::new(|_| CorePipeResponse::Hello {
                protocol: V7_PROTOCOL_NAME.into(),
                version: V7_PROTOCOL_VERSION,
                pid: std::process::id(),
            });
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let server_stop = Arc::clone(&stop);
        let worker =
            thread::spawn(move || server.serve_loop_with_ready(server_stop, handler, ready_tx));
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ready timed out")
            .expect("ready failed");

        thread::sleep(Duration::from_millis(20));

        let started = Instant::now();
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
        let elapsed = started.elapsed();
        println!(
            "overlapped_named_pipe_stop_flag_wake_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "AtomicBool-only stop took {elapsed:?} to wake idle ConnectNamedPipe"
        );
    }

    // Case 3: In-band CoreCommand::Shutdown flushes reply, wakes idle accept & idle clients, and frees all slots.
    {
        let name = unique_test_pipe_name("stop-cmd");
        let stop = Arc::new(AtomicBool::new(false));
        let server = Arc::new(NamedPipeServer::new(name.clone()));
        let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
            Arc::new(|request| match request {
                CorePipeRequest::Hello { .. } => CorePipeResponse::Hello {
                    protocol: V7_PROTOCOL_NAME.into(),
                    version: V7_PROTOCOL_VERSION,
                    pid: std::process::id(),
                },
                CorePipeRequest::Command { request_id, .. } => CorePipeResponse::Events {
                    request_id,
                    events: Vec::new(),
                },
                other => CorePipeResponse::Error {
                    request_id: None,
                    code: "unexpected".into(),
                    message: format!("unexpected: {other:?}"),
                },
            });
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let server_for_thread = Arc::clone(&server);
        let server_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            server_for_thread.serve_loop_with_ready(server_stop, handler, ready_tx)
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ready timed out")
            .expect("ready failed");

        let _idle_client = CoreIpcClient::connect_pipe(&name).expect("idle client connect");
        let mut controller = CoreIpcClient::connect_pipe(&name).expect("controller connect");

        let started = Instant::now();
        let events = controller
            .command(CoreCommand::Shutdown)
            .expect("shutdown command reply");
        assert!(events.is_empty());
        worker.join().unwrap().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "CoreCommand::Shutdown took {elapsed:?} to stop server"
        );

        let slot_deadline = Instant::now() + Duration::from_secs(1);
        while server.claimed_slots() > 0 && Instant::now() < slot_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            server.claimed_slots(),
            0,
            "idle client thread must exit and release its slot on shutdown"
        );
    }
}

#[cfg(windows)]
#[test]
fn overlapped_named_pipe_partial_frame_timeout_cancels_and_frees_slot() {
    let name = unique_test_pipe_name("partial-timeout");
    let stop = Arc::new(AtomicBool::new(false));
    let frame_timeout = Duration::from_millis(120);
    let server = Arc::new(
        NamedPipeServer::new(name.clone()).with_timeouts(Duration::from_millis(500), frame_timeout),
    );
    let stop_handle = server.stop_handle();
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|request| match request {
            CorePipeRequest::Hello { .. } => CorePipeResponse::Hello {
                protocol: V7_PROTOCOL_NAME.into(),
                version: V7_PROTOCOL_VERSION,
                pid: std::process::id(),
            },
            CorePipeRequest::Command { request_id, .. } => CorePipeResponse::Events {
                request_id,
                events: Vec::new(),
            },
            other => CorePipeResponse::Error {
                request_id: None,
                code: "unexpected".into(),
                message: format!("unexpected: {other:?}"),
            },
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_for_thread = Arc::clone(&server);
    let server_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        server_for_thread.serve_loop_with_ready(server_stop, handler, ready_tx)
    });
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ready timed out")
        .expect("ready failed");

    // While the accept loop is waiting in ConnectNamedPipe, it holds 1 pre-claimed
    // listening slot; each active client handler claims 1 additional slot.
    assert_eq!(server.claimed_slots(), 1);
    let wait_idle_slots = |label: &str| {
        let deadline = Instant::now() + Duration::from_secs(1);
        while server.claimed_slots() > 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            server.claimed_slots(),
            1,
            "connection slot was not freed after {label}"
        );
    };

    // 1. Incomplete payload: 4-byte length claims 64 bytes, only 4 bytes sent.
    {
        let mut client = NamedPipeClient::connect(&name, 2_000).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2)));
        let mut partial = 64u32.to_le_bytes().to_vec();
        partial.extend_from_slice(b"part");
        let started = Instant::now();
        client.write_all(&partial).unwrap();
        let occupied_deadline = Instant::now() + Duration::from_millis(100);
        while server.claimed_slots() < 2 && Instant::now() < occupied_deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            server.claimed_slots() >= 2,
            "expected active handler slot while partial frame is in flight"
        );
        match read_message::<CorePipeResponse>(&mut client)
            .expect("expected protocol_violation read to succeed")
            .expect("expected protocol_violation frame")
        {
            CorePipeResponse::Error { code, message, .. } => {
                assert_eq!(code, "protocol_violation");
                assert!(
                    message.contains("timed out"),
                    "unexpected timeout message: {message}"
                );
            }
            other => panic!("expected protocol_violation, got {other:?}"),
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(90) && elapsed < Duration::from_secs(1),
            "unexpected incomplete-payload timeout duration: {elapsed:?}"
        );
        assert!(matches!(
            read_message::<CorePipeResponse>(&mut client),
            Ok(None)
        ));
        drop(client);
        wait_idle_slots("incomplete payload timeout");
    }

    // 2. Drip-feed payload: progress MUST NOT renew the absolute body deadline.
    {
        let mut client = NamedPipeClient::connect(&name, 2_000).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2)));
        client.set_write_timeout(Some(Duration::from_millis(200)));
        let started = Instant::now();
        client.write_all(&32u32.to_le_bytes()).unwrap();
        for _ in 0..8 {
            if client.write_all(b"x").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        match read_message::<CorePipeResponse>(&mut client)
            .expect("expected protocol_violation read")
            .expect("expected protocol_violation frame")
        {
            CorePipeResponse::Error { code, message, .. } => {
                assert_eq!(code, "protocol_violation");
                assert!(
                    message.contains("timed out"),
                    "unexpected drip-feed message: {message}"
                );
            }
            other => panic!("expected protocol_violation, got {other:?}"),
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "drip-feed renewed body deadline: {elapsed:?}"
        );
        drop(client);
        wait_idle_slots("drip-feed body timeout");
    }

    // 3. Partial header: only 2 of 4 header bytes sent.
    {
        let mut client = NamedPipeClient::connect(&name, 2_000).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2)));
        let started = Instant::now();
        client.write_all(&[10u8, 0u8]).unwrap();
        match read_message::<CorePipeResponse>(&mut client)
            .expect("expected protocol_violation read")
            .expect("expected protocol_violation frame")
        {
            CorePipeResponse::Error { code, message, .. } => {
                assert_eq!(code, "protocol_violation");
                assert!(
                    message.contains("timed out"),
                    "unexpected partial-header message: {message}"
                );
            }
            other => panic!("expected protocol_violation, got {other:?}"),
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(90) && elapsed < Duration::from_secs(1),
            "unexpected partial-header timeout duration: {elapsed:?}"
        );
        drop(client);
        wait_idle_slots("partial header timeout");
    }

    // 4. Server remains completely healthy and serves a normal client afterwards.
    {
        let mut client = CoreIpcClient::connect_pipe(&name).expect("healthy client connect");
        assert!(client.command(CoreCommand::Ping).unwrap().is_empty());
        drop(client);
        wait_idle_slots("healthy follow-up client");
    }

    stop.store(true, Ordering::SeqCst);
    stop_handle.signal();
    worker.join().unwrap().unwrap();
    assert_eq!(
        server.claimed_slots(),
        0,
        "all slots must be released after server shutdown"
    );
}

#[cfg(windows)]
#[test]
fn overlapped_named_pipe_client_timeout_cancels_cleanly() {
    let name = unique_test_pipe_name("client-timeout");
    let stop = Arc::new(AtomicBool::new(false));
    let server = NamedPipeServer::new(name.clone());
    let stop_handle = server.stop_handle();
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|request| {
            thread::sleep(Duration::from_millis(350));
            match request {
                CorePipeRequest::Command { request_id, .. } => CorePipeResponse::Events {
                    request_id,
                    events: Vec::new(),
                },
                _ => CorePipeResponse::Hello {
                    protocol: V7_PROTOCOL_NAME.into(),
                    version: V7_PROTOCOL_VERSION,
                    pid: std::process::id(),
                },
            }
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_stop = Arc::clone(&stop);
    let worker =
        thread::spawn(move || server.serve_loop_with_ready(server_stop, handler, ready_tx));
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ready timed out")
        .expect("ready failed");

    let mut client = NamedPipeClient::connect(&name, 2_000).expect("connect");
    let started = Instant::now();
    let err = client
        .request_with_timeout(
            &CorePipeRequest::Command {
                request_id: 1,
                command: CoreCommand::Ping,
            },
            Duration::from_millis(80),
        )
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        err.contains("timed out"),
        "expected client read timeout error, got: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(60) && elapsed < Duration::from_millis(300),
        "client timeout took unexpected duration: {elapsed:?}"
    );

    drop(client);
    stop.store(true, Ordering::SeqCst);
    stop_handle.signal();
    worker.join().unwrap().unwrap();
}

#[test]
fn snapshot_state_with_browser_reports_connection_flag_from_task_pages() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(move |request| match request {
            CorePipeRequest::Hello { .. } => CorePipeResponse::Hello {
                protocol: V7_PROTOCOL_NAME.into(),
                version: V7_PROTOCOL_VERSION,
                pid: std::process::id(),
            },
            CorePipeRequest::Capabilities { request_id } => CorePipeResponse::Capabilities {
                request_id,
                product_version: "10.1.0".into(),
                protocol_version: V7_PROTOCOL_VERSION,
                commands: vec!["list_tasks_paged".into(), "event_batch_resync".into()],
                settings: Vec::new(),
                max_frame_bytes: V7_PIPE_MAX_FRAME as u64,
            },
            CorePipeRequest::ListTasks { request_id, .. } => CorePipeResponse::TaskPage {
                request_id,
                page: hls_protocol::TaskPage {
                    tasks: Vec::new(),
                    next: None,
                    sequence: 5,
                    browser_connected: true,
                },
            },
            CorePipeRequest::Snapshot { request_id } => CorePipeResponse::Snapshot {
                request_id,
                tasks: Vec::new(),
                latest_sequence: 9,
                browser_connected: false,
            },
            _ => CorePipeResponse::Error {
                request_id: None,
                code: "unexpected".into(),
                message: "unexpected request".into(),
            },
        });
    let server_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || serve_tcp_listener(listener, server_stop, handler));

    let mut client = CoreIpcClient::connect_addr(addr).unwrap();
    let (tasks, seq, browser_connected) = client.snapshot_state_with_browser().unwrap();
    assert!(tasks.is_empty());
    assert_eq!(seq, 5);
    assert!(browser_connected);

    assert_eq!(client.snapshot_state().unwrap().1, 5);

    drop(client);
    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(50));
    worker.join().unwrap().unwrap();
}

#[cfg(windows)]
#[test]
fn pipe_endpoints_reject_empty_or_interior_nul_names() {
    assert!(NamedPipeClient::connect("", 10).is_err());
    assert!(NamedPipeClient::connect("\\\\.\\pipe\\HLSDownloader\0trunc", 10).is_err());
    let server = NamedPipeServer::new("\\\\.\\pipe\\HLSDownloader\0trunc");
    let stop = Arc::new(AtomicBool::new(false));
    let handler = Arc::new(|_: CorePipeRequest| CorePipeResponse::Error {
        request_id: None,
        code: "unused".into(),
        message: String::new(),
    });
    assert!(server.serve_loop(stop, handler).is_err());
}

#[test]
fn tcp_server_closes_idle_connection_quietly_and_times_out_partial_header_on_frame_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let idle_timeout = Duration::from_millis(90);
    let frame_timeout = Duration::from_millis(80);
    let handler = |request: CorePipeRequest| match request {
        CorePipeRequest::Hello { .. } => CorePipeResponse::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
            pid: 1,
        },
        other => CorePipeResponse::Error {
            request_id: other.request_id(),
            code: "unexpected".into(),
            message: format!("{other:?}"),
        },
    };

    // 1. Completely idle TCP connection (header_offset == 0) closes quietly with Ok(())
    //    without sending protocol_violation or stalling in 2s linger_close.
    let server_idle = {
        let listener_clone = listener.try_clone().unwrap();
        thread::spawn(move || {
            let (stream, _) = listener_clone.accept().unwrap();
            handle_stream_with_timeouts(
                stream,
                &handler,
                &AtomicBool::new(false),
                idle_timeout,
                frame_timeout,
            )
        })
    };
    let mut idle_client = TcpStream::connect(addr).unwrap();
    idle_client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let idle_started = Instant::now();
    assert!(
        matches!(read_message::<CorePipeResponse>(&mut idle_client), Ok(None)),
        "idle close at offset 0 must not emit protocol_violation"
    );
    assert!(
        idle_started.elapsed() < Duration::from_millis(600),
        "idle TCP close must not wait for 2s linger_close: {:?}",
        idle_started.elapsed()
    );
    assert!(server_idle.join().unwrap().is_ok());

    // 2. 2-byte partial TCP header tightens from 5s idle budget to 80ms frame budget
    //    and emits protocol_violation.
    let long_idle = Duration::from_secs(5);
    let server_partial = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle_stream_with_timeouts(
            stream,
            &handler,
            &AtomicBool::new(false),
            long_idle,
            frame_timeout,
        )
    });
    let mut partial_client = TcpStream::connect(addr).unwrap();
    partial_client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let partial_started = Instant::now();
    partial_client.write_all(&[8u8, 0u8]).unwrap();
    match read_message::<CorePipeResponse>(&mut partial_client)
        .expect("expected protocol_violation read")
        .expect("expected protocol_violation frame")
    {
        CorePipeResponse::Error { code, message, .. } => {
            assert_eq!(code, "protocol_violation");
            assert!(message.contains("timed out"), "unexpected: {message}");
        }
        other => panic!("expected protocol_violation, got {other:?}"),
    }
    assert!(
        partial_started.elapsed() < Duration::from_secs(1),
        "partial TCP header must tighten to frame_timeout instead of 5s idle_timeout: {:?}",
        partial_started.elapsed()
    );
    drop(partial_client);
    assert!(server_partial.join().unwrap().is_err());
}

#[cfg(windows)]
#[test]
fn pipe_server_closes_idle_connection_at_offset_zero_without_protocol_violation_and_rejects_duplicate_first_instance(
) {
    let name = unique_test_pipe_name("idle-and-first-instance");
    let stop = Arc::new(AtomicBool::new(false));
    let server = Arc::new(
        NamedPipeServer::new(name.clone())
            .with_timeouts(Duration::from_millis(90), Duration::from_millis(60)),
    );
    let stop_handle = server.stop_handle();
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|_| CorePipeResponse::Hello {
            protocol: V7_PROTOCOL_NAME.into(),
            version: V7_PROTOCOL_VERSION,
            pid: std::process::id(),
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_for_thread = Arc::clone(&server);
    let server_stop = Arc::clone(&stop);
    let server_handler = Arc::clone(&handler);
    let worker = thread::spawn(move || {
        server_for_thread.serve_loop_with_ready(server_stop, server_handler, ready_tx)
    });
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    // 1. Second NamedPipeServer::serve_loop (ready = None) on the same pipe name must
    //    immediately fail StartupFailed instead of spinning every 40ms!
    let conflict_started = Instant::now();
    let conflict_stop = Arc::new(AtomicBool::new(false));
    let conflict = NamedPipeServer::new(name.clone()).serve_loop(conflict_stop, handler);
    assert!(conflict.is_err(), "duplicate pipe server must fail startup");
    assert!(
        conflict_started.elapsed() < Duration::from_millis(500),
        "serve_loop must fail immediately on first_instance conflict"
    );

    // 2. Idle client at offset == 0 closes quietly (EOF, no protocol_violation frame) and frees slot.
    let mut idle_client = NamedPipeClient::connect(&name, 2_000).unwrap();
    idle_client.set_read_timeout(Some(Duration::from_secs(1)));
    assert!(
        matches!(read_message::<CorePipeResponse>(&mut idle_client), Ok(None)),
        "idle pipe connection at offset 0 must close quietly without protocol_violation"
    );
    drop(idle_client);
    let deadline = Instant::now() + Duration::from_secs(1);
    while server.claimed_slots() > 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.claimed_slots(), 1);

    stop.store(true, Ordering::SeqCst);
    stop_handle.signal();
    worker.join().unwrap().unwrap();
}

#[test]
fn ipc_clients_fail_closed_on_desync_protocol_violation_or_unexpected_hello() {
    for scenario in [
        "request_id_mismatch",
        "unexpected_hello",
        "protocol_violation",
        "bad_json",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(
                read_message::<CorePipeRequest>(&mut stream).unwrap(),
                Some(hello_request())
            );
            write_message(
                &mut stream,
                &CorePipeResponse::Hello {
                    protocol: V7_PROTOCOL_NAME.into(),
                    version: V7_PROTOCOL_VERSION,
                    pid: 1,
                },
            )
            .unwrap();

            let _req = read_message::<CorePipeRequest>(&mut stream)
                .unwrap()
                .unwrap();
            match scenario {
                "request_id_mismatch" => {
                    write_message(
                        &mut stream,
                        &CorePipeResponse::Events {
                            request_id: 999,
                            events: Vec::new(),
                        },
                    )
                    .unwrap();
                }
                "unexpected_hello" => {
                    write_message(
                        &mut stream,
                        &CorePipeResponse::Hello {
                            protocol: V7_PROTOCOL_NAME.into(),
                            version: V7_PROTOCOL_VERSION,
                            pid: 1,
                        },
                    )
                    .unwrap();
                }
                "protocol_violation" => {
                    write_message(
                        &mut stream,
                        &CorePipeResponse::Error {
                            request_id: None,
                            code: "protocol_violation".into(),
                            message: "bad frame".into(),
                        },
                    )
                    .unwrap();
                }
                "bad_json" => {
                    let bad = b"{not-json";
                    let mut raw = (bad.len() as u32).to_le_bytes().to_vec();
                    raw.extend_from_slice(bad);
                    stream.write_all(&raw).unwrap();
                }
                _ => unreachable!(),
            }
            // Because the client must drop its underlying TcpStream immediately on failure,
            // reading the next byte on the server must observe EOF promptly without hanging!
            stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let mut probe = [0u8; 1];
            let eof_or_reset = match stream.read(&mut probe) {
                Ok(0) => true,
                Err(e) => {
                    e.kind() != std::io::ErrorKind::TimedOut
                        && e.kind() != std::io::ErrorKind::WouldBlock
                }
                Ok(_) => false,
            };
            assert!(
                eof_or_reset,
                "client failed to close underlying socket immediately on {scenario}"
            );
        });

        let mut client = CoreIpcClient::connect_addr(addr).unwrap();
        let first_err = client
            .request(&CorePipeRequest::Command {
                request_id: 7,
                command: CoreCommand::Ping,
            })
            .unwrap_err();
        assert!(
            first_err.starts_with("Core IPC ") || first_err.starts_with("Core pipe "),
            "scenario={scenario} first_err={first_err}"
        );
        server.join().unwrap();

        // Subsequent call on the poisoned client fails closed immediately.
        let second_err = client
            .request(&CorePipeRequest::Command {
                request_id: 8,
                command: CoreCommand::Ping,
            })
            .unwrap_err();
        assert_eq!(second_err, "Core IPC closed");
    }
}

#[cfg(windows)]
#[test]
fn named_pipe_client_fails_closed_on_mismatched_request_id() {
    let name = unique_test_pipe_name("client-fail-closed");
    let stop = Arc::new(AtomicBool::new(false));
    let server = NamedPipeServer::new(name.clone());
    let stop_handle = server.stop_handle();
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(|_| CorePipeResponse::Events {
            request_id: 404,
            events: Vec::new(),
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_stop = Arc::clone(&stop);
    let worker =
        thread::spawn(move || server.serve_loop_with_ready(server_stop, handler, ready_tx));
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    let mut client = NamedPipeClient::connect(&name, 2_000).unwrap();
    let err = client
        .request(&CorePipeRequest::Command {
            request_id: 1,
            command: CoreCommand::Ping,
        })
        .unwrap_err();
    assert!(err.contains("request_id mismatch"), "{err}");
    let after = client
        .request(&CorePipeRequest::Command {
            request_id: 2,
            command: CoreCommand::Ping,
        })
        .unwrap_err();
    assert_eq!(after, "Core pipe closed");

    stop.store(true, Ordering::SeqCst);
    stop_handle.signal();
    worker.join().unwrap().unwrap();
}

#[cfg(windows)]
#[test]
fn named_pipe_client_connect_and_request_with_deadline_bounds_hanging_peer() {
    let name = unique_test_pipe_name("deadline-hanging-peer");
    let stop = Arc::new(AtomicBool::new(false));
    let server = NamedPipeServer::new(name.clone());
    let stop_handle = server.stop_handle();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let (received_tx, received_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync> =
        Arc::new(move |request| {
            let _ = received_tx.try_send(());
            let _ = release_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv_timeout(Duration::from_secs(5));
            match request {
                CorePipeRequest::Command { request_id, .. } => CorePipeResponse::Events {
                    request_id,
                    events: Vec::new(),
                },
                _ => CorePipeResponse::Hello {
                    protocol: V7_PROTOCOL_NAME.into(),
                    version: V7_PROTOCOL_VERSION,
                    pid: std::process::id(),
                },
            }
        });
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let server_stop = Arc::clone(&stop);
    let worker =
        thread::spawn(move || server.serve_loop_with_ready(server_stop, handler, ready_tx));
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ready timed out")
        .expect("ready failed");

    // 1. An already-expired deadline fails immediately without waiting.
    let expired_started = Instant::now();
    let expired_err = NamedPipeClient::connect_with_deadline(&name, Instant::now())
        .err()
        .expect("expired connect_with_deadline should fail");
    assert!(expired_err.contains("timed out"), "{expired_err}");
    assert!(
        expired_started.elapsed() < Duration::from_millis(100),
        "expired connect_with_deadline waited too long: {:?}",
        expired_started.elapsed()
    );

    // 2. Peer accepts connection and never replies to `OpenMain`:
    //    shared total deadline bounds connect + write + read (never waiting 180s).
    let started = Instant::now();
    let deadline = started + Duration::from_millis(220);
    let mut client =
        NamedPipeClient::connect_with_deadline(&name, deadline).expect("connect_with_deadline");
    let err = client
        .request_with_deadline(
            &CorePipeRequest::Command {
                request_id: 1,
                command: CoreCommand::OpenMain {
                    launch_id: Some("deadline-test".into()),
                },
            },
            deadline,
        )
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        err.contains("timed out"),
        "expected deadline timeout error, got: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(180) && elapsed < Duration::from_secs(1),
        "deadline request took unexpected duration: {elapsed:?}"
    );
    // Confirm server actually accepted and received the frame before timing out.
    received_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("server did not receive OpenMain request");
    // Client fails closed after timeout so half-read frames can never desync subsequent calls.
    let after = client
        .request_with_deadline(
            &CorePipeRequest::Command {
                request_id: 2,
                command: CoreCommand::Ping,
            },
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap_err();
    assert_eq!(after, "Core pipe closed");

    drop(client);
    let _ = release_tx.send(());
    stop.store(true, Ordering::SeqCst);
    stop_handle.signal();
    worker.join().unwrap().unwrap();
}
