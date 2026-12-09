use super::*;

#[test]
fn manual_stop_discards_uncommitted_future_audio_before_finish() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("ws://{}", listener.local_addr().unwrap());
                let appended = Arc::new(Notify::new());
                let received = appended.clone();
                let provider = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    let mut types = Vec::new();
                    while let Some(Ok(frame)) = socket.next().await {
                        let Message::Text(text) = frame else { continue };
                        let event: Value = serde_json::from_str(&text).unwrap();
                        let kind = string(&event, "type").to_string();
                        types.push(kind.clone());
                        match kind.as_str() {
                            "session.update" => {
                                assert!(event["session"]["turn_detection"].is_null());
                                socket
                                    .send(Message::Text(
                                        json!({"type":"session.updated"}).to_string().into(),
                                    ))
                                    .await
                                    .unwrap();
                            }
                            "input_audio_buffer.append" => received.notify_one(),
                            "session.finish" => {
                                assert_eq!(
                                    &types[types.len() - 2..],
                                    &["input_audio_buffer.clear", "session.finish"]
                                );
                                socket
                                    .send(Message::Text(
                                        json!({"type":"session.finished"}).to_string().into(),
                                    ))
                                    .await
                                    .unwrap();
                                break;
                            }
                            _ => {}
                        }
                    }
                });
                let state = Arc::new(Mutex::new(State {
                    status: "connecting",
                    error: String::new(),
                    epoch: 0,
                    sequence: 0,
                    events: VecDeque::new(),
                    last_seen: Instant::now(),
                }));
                let (tx, rx) = mpsc::channel(16);
                let stop = Arc::new(Notify::new());
                let worker_state = state.clone();
                let worker_stop = stop.clone();
                let worker = tokio::spawn(async move {
                    run(
                        &endpoint,
                        "test",
                        "",
                        "en",
                        "zh",
                        rx,
                        worker_stop,
                        worker_state,
                        true,
                    )
                    .await
                });
                tx.send(Input::Audio {
                    pcm: vec![0; 8000],
                    position: 20.0,
                    rate: 1.0,
                    epoch: 0,
                })
                .await
                .unwrap();
                appended.notified().await;
                state.lock().unwrap().status = "stopping";
                stop.notify_one();
                worker.await.unwrap().unwrap();
                provider.await.unwrap();
                assert!(state.lock().unwrap().events.is_empty());
            })
            .await
            .expect("manual stop timed out");
        });
}

#[test]
fn prepared_window_requires_contiguous_original_audio_and_completed_translation() {
    let state = Arc::new(Mutex::new(State {
        status: "running",
        error: String::new(),
        epoch: 2,
        sequence: 0,
        events: VecDeque::new(),
        last_seen: Instant::now(),
    }));
    let mut decoder = Decoder {
        manual: true,
        ..Decoder::default()
    };
    decoder.manual_audio(8000, 10.0, 1.0).unwrap();
    assert!(decoder.manual_audio(8000, 10.5, 1.0).is_err());
    assert!(decoder.manual_audio(8000, 10.25, 2.0).is_err());
    accept_event(
        &json!({"type":"response.created", "response":{"id":"response-1"}}),
        &mut decoder,
        &state,
        2,
    )
    .unwrap();
    decoder.manual_audio(8000, 10.25, 1.0).unwrap();
    assert!(decoder.commit_window(10.0, 11.0).is_err());
    decoder.commit_window(10.0, 10.5).unwrap();
    assert!(decoder.manual_audio(8000, 10.5, 1.0).is_err());
    for event in [
        json!({"type":"conversation.item.input_audio_transcription.text", "item_id":"input", "text":"partial"}),
        json!({"type":"conversation.item.created", "item":{"id":"output", "role":"assistant"}, "previous_item_id":"input"}),
        json!({"type":"input_audio_buffer.committed", "item_id":"input"}),
        json!({"type":"conversation.item.input_audio_transcription.completed", "item_id":"input", "transcript":"source"}),
        json!({"type":"response.text.done", "item_id":"output", "text":"译文"}),
    ] {
        accept_event(&event, &mut decoder, &state, 2).unwrap();
    }
    assert!(state
        .lock()
        .unwrap()
        .events
        .iter()
        .all(|e| e["type"] != "ready"));
    accept_event(
        &json!({"type":"response.done", "response":{"id":"response-1", "status":"completed"}}),
        &mut decoder,
        &state,
        2,
    )
    .unwrap();
    let locked = state.lock().unwrap();
    let ready = locked.events.back().unwrap();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["start"], 10.0);
    assert_eq!(ready["end"], 10.5);
    assert!(locked
        .events
        .iter()
        .filter(|e| e["type"] == "cue")
        .all(|e| e["start"] == 10.0 && e["end"] == 10.5));
    drop(locked);
    assert!(decoder.response_id.is_empty());
    decoder.manual_audio(8000, 10.5, 1.0).unwrap();
    decoder.commit_window(10.5, 10.75).unwrap();
    accept_event(
        &json!({"type":"response.created", "response":{"id":"response-2"}}),
        &mut decoder,
        &state,
        2,
    )
    .unwrap();
    accept_event(
        &json!({"type":"response.done", "response":{"id":"response-2", "status":"completed"}}),
        &mut decoder,
        &state,
        2,
    )
    .unwrap();
    assert_eq!(state.lock().unwrap().events.back().unwrap()["end"], 10.75);
}

#[test]
fn incomplete_or_stale_responses_never_mark_a_window_ready() {
    for (response_id, status, event_epoch) in [
        ("wrong", "completed", 1),
        ("current", "failed", 1),
        ("current", "completed", 0),
    ] {
        let state = Arc::new(Mutex::new(State {
            status: "running",
            error: String::new(),
            epoch: 1,
            sequence: 0,
            events: VecDeque::new(),
            last_seen: Instant::now(),
        }));
        let mut decoder = Decoder {
            manual: true,
            ..Decoder::default()
        };
        decoder.manual_audio(8000, 0.0, 1.0).unwrap();
        decoder.commit_window(0.0, 0.25).unwrap();
        decoder.response_id = "current".into();
        let result = accept_event(
            &json!({"type":"response.done", "response":{"id":response_id, "status":status}}),
            &mut decoder,
            &state,
            event_epoch,
        );
        if event_epoch == 1 {
            assert!(result.is_err());
        }
        assert!(state.lock().unwrap().events.is_empty());
    }
}

#[test]
fn rustls_client_config_uses_a_crypto_provider() {
    let _config = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
}

#[test]
fn provider_configuration_validation_and_endpoints_are_provider_specific() {
    let service = SubtitleService::default();
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    assert_eq!(configuration(&core).unwrap()["provider"], DASHSCOPE);
    assert!(realtime_endpoint(DASHSCOPE, "space", "cn-beijing")
        .unwrap()
        .starts_with("wss://space.cn-beijing.maas.aliyuncs.com/"));
    assert_eq!(
        realtime_endpoint(QWENCLOUD, "", "").unwrap(),
        format!("{QWENCLOUD_ENDPOINT}?model={MODEL}")
    );
    assert!(realtime_endpoint("unknown", "space", "cn-beijing").is_err());
    for invalid in [
        "workspace/other",
        "bad.example",
        "u@host",
        "-space",
        "space-",
    ] {
        assert!(realtime_endpoint(DASHSCOPE, invalid, "cn-beijing").is_err());
    }

    assert!(service
        .dispatch(&core, &json!({"action":"configure","provider":"unknown"}))
        .is_err());
    assert!(service
        .dispatch(&core, &json!({"action":"configure","provider":"dashscope","workspace":"","region":"cn-beijing"}))
        .is_err());
    assert!(service
        .dispatch(&core, &json!({"action":"configure","provider":"dashscope","workspace":"space","region":"unknown"}))
        .is_err());
    let configured = service
        .dispatch(&core, &json!({"action":"configure","provider":"qwencloud"}))
        .unwrap();
    assert_eq!(configured["provider"], QWENCLOUD);
    assert_eq!(configured["workspace"], "");
    assert!(service
        .dispatch(&core, &json!({"action":"configure","provider":"dashscope","workspace":"","region":"cn-beijing"}))
        .is_err());
    assert_eq!(configuration(&core).unwrap()["provider"], QWENCLOUD);
}

#[test]
fn desktop_subtitle_preferences_persist_and_invalid_edits_do_not_replace_them() {
    let service = SubtitleService::default();
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    let preferences = json!({"enabled": true, "source": "ja", "target": "zh",
        "offset": -0.4, "showSource": false, "prefetch": true});
    let saved = service
        .dispatch(
            &core,
            &json!({"action": "configure",
        "provider": "qwencloud", "preferences": preferences}),
        )
        .unwrap();
    assert_eq!(saved["preferences"], preferences);
    assert!(saved.get("api_key").is_none());
    for invalid in [
        json!({"target": "unsupported"}),
        json!({"offset": 31}),
        json!({"enabled": "true"}),
        json!({"api_key": "must-not-be-stored-here"}),
    ] {
        assert!(service
            .dispatch(
                &core,
                &json!({"action": "configure", "provider": "qwencloud",
            "preferences": invalid})
            )
            .is_err());
        assert_eq!(configuration(&core).unwrap()["preferences"], preferences);
    }
    service
        .dispatch(
            &core,
            &json!({"action": "configure", "provider": "qwencloud"}),
        )
        .unwrap();
    assert_eq!(configuration(&core).unwrap()["preferences"], preferences);
}

#[test]
fn hostile_requests_cannot_change_another_owner_or_reset_a_full_queue() {
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    let service = SubtitleService::default();
    let state = Arc::new(Mutex::new(State {
        status: "running",
        error: String::new(),
        epoch: 7,
        sequence: 0,
        events: VecDeque::new(),
        last_seen: Instant::now(),
    }));
    let (input, mut receiver) = mpsc::channel(1);
    let stop = Arc::new(Notify::new());
    service.sessions.lock().unwrap().insert(
        "test".into(),
        Session {
            owner: "owner".into(),
            input,
            stop: stop.clone(),
            state: state.clone(),
            audio_source: None,
            player_generation: None,
            decode_active: Arc::new(AtomicBool::new(false)),
        },
    );
    for action in ["audio", "reset", "poll", "stop"] {
        assert!(service
            .dispatch(
                &core,
                &json!({"action":action,"session_id":"test","owner":"other","epoch":8})
            )
            .is_err());
    }
    for audio in [
        "not-base64!".to_string(),
        STANDARD.encode([0]),
        STANDARD.encode(vec![0; 32_002]),
    ] {
        assert!(service
            .dispatch(
                &core,
                &json!({"action":"audio","session_id":"test","owner":"owner",
            "audio":audio,"position":0,"rate":1,"epoch":7})
            )
            .is_err());
    }
    service
        .dispatch(
            &core,
            &json!({"action":"audio","session_id":"test","owner":"owner",
        "audio":STANDARD.encode([0,0]),"position":120,"rate":2,"epoch":7}),
        )
        .unwrap();
    assert!(service
        .dispatch(
            &core,
            &json!({"action":"reset","session_id":"test","owner":"owner","epoch":8})
        )
        .is_err());
    assert_eq!(state.lock().unwrap().epoch, 7);
    assert!(
        matches!(receiver.try_recv().unwrap(), Input::Audio { position, epoch: 7, .. } if position == 120.0)
    );
    service
        .dispatch(
            &core,
            &json!({"action":"reset","session_id":"test","owner":"owner","epoch":8}),
        )
        .unwrap();
    assert!(matches!(receiver.try_recv().unwrap(), Input::Reset(8)));
    for action in ["reset", "audio"] {
        assert!(service
            .dispatch(
                &core,
                &json!({"action":action,"session_id":"test",
            "owner":"owner","epoch":7,"audio":STANDARD.encode([0,0]),"position":1,"rate":1})
            )
            .is_err());
    }
    assert!(receiver.try_recv().is_err());
    service
        .dispatch(
            &core,
            &json!({"action":"audio","session_id":"test","owner":"owner",
        "audio":STANDARD.encode([0,0]),"position":121,"rate":1,"epoch":8}),
        )
        .unwrap();
    state
        .lock()
        .unwrap()
        .push(json!({"type":"cue","text":"尾部字幕"}));
    service
        .dispatch(
            &core,
            &json!({"action":"stop","session_id":"test","owner":"owner"}),
        )
        .unwrap();
    assert_eq!(state.lock().unwrap().status, "stopping");
    assert_eq!(service.sessions.lock().unwrap().len(), 1);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Input::Audio { epoch: 8, .. }
    ));
    let polled = service
        .dispatch(
            &core,
            &json!({"action":"poll","session_id":"test","owner":"owner","after_sequence":0}),
        )
        .unwrap();
    assert_eq!(polled["events"][0]["text"], "尾部字幕");
}

#[test]
fn long_unicode_cues_paginate_below_native_message_limit_without_loss() {
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    let service = SubtitleService::default();
    let mut state = State {
        status: "running",
        error: String::new(),
        epoch: 0,
        sequence: 0,
        events: VecDeque::new(),
        last_seen: Instant::now(),
    };
    for index in 0..100 {
        let character = if index < 50 { "\u{1}" } else { "😀" };
        state.push(json!({"type":"cue","id":index.to_string(),"text":character.repeat(4096),"start":index,"end":index+1}));
    }
    let (input, _receiver) = mpsc::channel(1);
    service.sessions.lock().unwrap().insert(
        "test".into(),
        Session {
            owner: "owner".into(),
            input,
            stop: Arc::new(Notify::new()),
            state: Arc::new(Mutex::new(state)),
            audio_source: None,
            player_generation: None,
            decode_active: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut after = 0;
    let mut sequences = Vec::new();
    while after < 100 {
        let response = service.dispatch(&core, &json!({"action":"poll","session_id":"test","owner":"owner","after_sequence":after})).unwrap();
        assert!(serde_json::to_vec(&response).unwrap().len() < 1024 * 1024);
        sequences.extend(
            response["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["sequence"].as_u64().unwrap()),
        );
        after = response["latest_sequence"].as_u64().unwrap();
    }
    assert_eq!(sequences, (1..=100).collect::<Vec<_>>());
}

#[test]
fn websocket_disconnect_and_invalid_payload_fail_without_fabricated_cues() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for terminal in [Message::Close(None), Message::Text("invalid JSON".into())] {
            tokio::time::timeout(Duration::from_secs(5), async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("ws://{}/realtime", listener.local_addr().unwrap());
                let provider = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    assert!(matches!(
                        socket.next().await.unwrap().unwrap(),
                        Message::Text(_)
                    ));
                    socket
                        .send(Message::Text(
                            json!({"type":"session.updated"}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                    while let Some(Ok(frame)) = socket.next().await {
                        if matches!(frame, Message::Text(_)) {
                            break;
                        }
                    }
                    socket.send(terminal).await.unwrap();
                });
                let state = Arc::new(Mutex::new(State {
                    status: "connecting",
                    error: String::new(),
                    epoch: 0,
                    sequence: 0,
                    events: VecDeque::new(),
                    last_seen: Instant::now(),
                }));
                let (tx, rx) = mpsc::channel(1);
                tx.send(Input::Audio {
                    pcm: vec![0; 8000],
                    position: 0.0,
                    rate: 1.0,
                    epoch: 0,
                })
                .await
                .unwrap();
                assert!(run(
                    &endpoint,
                    "test",
                    "",
                    "auto",
                    "zh",
                    rx,
                    Arc::new(Notify::new()),
                    state.clone(),
                    false
                )
                .await
                .is_err());
                assert!(state.lock().unwrap().events.is_empty());
                provider.await.unwrap();
            })
            .await
            .expect("failure boundary timed out");
        }
    });
}

#[test]
fn metadata_only_events_evict_old_items_and_keep_recent_associations() {
    let mut decoder = Decoder::default();
    for index in 0..600 {
        decoder.decode(
            &json!({"type":"conversation.item.created", "previous_item_id":"utterance",
            "item":{"id":index.to_string(),"role":"assistant"}}),
        );
    }
    assert_eq!(decoder.items.len(), 512);
    assert!(!decoder.items.contains_key("0"));
    assert_eq!(decoder.items["599"].previous.as_deref(), Some("utterance"));
}

#[test]
fn source_and_translation_are_paired_by_item_at_nonzero_seek_and_rate() {
    let mut d = Decoder::default();
    d.audio(8000, 120.0, 2.0);
    d.audio(8000, 120.5, 2.0);
    d.decode(&json!({"type":"input_audio_buffer.speech_started","item_id":"speech","audio_start_ms":100}));
    d.decode(
        &json!({"type":"input_audio_buffer.speech_stopped","item_id":"speech","audio_end_ms":400}),
    );
    d.decode(&json!({"type":"conversation.item.created","item":{"id":"answer","role":"assistant"},"previous_item_id":"speech"}));
    let partial = d
        .decode(&json!({"type":"response.text.text","item_id":"answer","text":"你好"}))
        .unwrap();
    assert_eq!(partial["text"], "你好");
    assert_eq!(partial["final"], false);
    let t = d
        .decode(&json!({"type":"response.text.done","item_id":"answer","text":"你好"}))
        .unwrap();
    let s = d.decode(&json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"speech","transcript":"hello"})).unwrap();
    assert_eq!(t["id"], s["id"]);
    assert_eq!(t["start"], json!(120.2));
    assert_eq!(t["end"], json!(120.8));
}

#[test]
#[cfg(windows)]
fn configuration_does_not_return_the_key_and_clear_removes_it() {
    let service = SubtitleService::default();
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    let configured = service
        .dispatch(
            &core,
            &json!({"action":"configure","provider":"qwencloud","api_key":"secret-for-test"}),
        )
        .unwrap();
    assert_eq!(configured["provider"], QWENCLOUD);
    assert_eq!(configured["has_key"], true);
    assert!(!configured.to_string().contains("secret-for-test"));
    assert!(core
        .load_credential(KEY_REF)
        .unwrap()
        .unwrap()
        .starts_with("dpapi:"));
    let cleared = service
        .dispatch(
            &core,
            &json!({"action":"configure","provider":"qwencloud","clear_key":true}),
        )
        .unwrap();
    assert_eq!(cleared["has_key"], false);
}

#[test]
// tungstenite 握手回调的错误类型由库固定为 HTTP Response，无法在调用处装箱。
#[allow(clippy::result_large_err)]
fn websocket_pcm_translation_and_seek_reset_use_real_transport() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}/realtime", listener.local_addr().unwrap());
            let provider = tokio::spawn(async move {
                for epoch in 0..2 {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_hdr_async(tcp, |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                        assert_eq!(request.headers()["Authorization"], "Bearer test-secret");
                        Ok(response)
                    }).await.unwrap();
                    let Message::Text(text) = socket.next().await.unwrap().unwrap() else { panic!("missing setup"); };
                    let update: Value = serde_json::from_str(&text).unwrap();
                    assert!(update.pointer("/session/input_audio_transcription/language").is_none());
                    assert_eq!(update.pointer("/session/translation/language").unwrap(), "zh");
                    socket.send(Message::Text(json!({"type":"session.updated"}).to_string().into())).await.unwrap();
                    loop {
                        let frame = socket.next().await.unwrap().unwrap();
                        if let Message::Text(text) = frame {
                            let message: Value = serde_json::from_str(&text).unwrap();
                            assert_eq!(message["type"], "input_audio_buffer.append");
                            assert_eq!(STANDARD.decode(string(&message,"audio")).unwrap(), vec![0; 8000]);
                            break;
                        }
                    }
                    let events = [
                        json!({"type":"input_audio_buffer.speech_started","item_id":"source","audio_start_ms":0}),
                        json!({"type":"input_audio_buffer.speech_stopped","item_id":"source","audio_end_ms":250}),
                        json!({"type":"conversation.item.created","item":{"id":"target","role":"assistant"},"previous_item_id":"source"}),
                        json!({"type":"response.text.done","item_id":"target","text":"真实链路"}),
                        json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"source","transcript":"transport"}),
                    ];
                    if epoch == 0 {
                        for event in &events {
                            socket.send(Message::Text(event.to_string().into())).await.unwrap();
                        }
                        while let Some(Ok(frame)) = socket.next().await { if matches!(frame, Message::Close(_)) { break; } }
                    } else {
                        loop {
                            if let Some(Ok(Message::Text(text))) = socket.next().await {
                                let event: Value = serde_json::from_str(&text).unwrap();
                                if event["type"] == "session.finish" { break; }
                            }
                        }
                        for event in events {
                            socket.send(Message::Text(event.to_string().into())).await.unwrap();
                        }
                        socket.send(Message::Text(json!({"type":"session.finished"}).to_string().into())).await.unwrap();
                    }
                }
            });
            let state = Arc::new(Mutex::new(State { status:"connecting", error:String::new(), epoch:0, sequence:0, events:VecDeque::new(), last_seen:Instant::now() }));
            let (tx, rx) = mpsc::channel(16);
            let worker_state = state.clone();
            let stop = Arc::new(Notify::new());
            let worker_stop = stop.clone();
            let worker = tokio::spawn(async move { run(&endpoint,"test-secret","","auto","zh",rx,worker_stop,worker_state,false).await });
            for epoch in 0..2 {
                if epoch > 0 {
                    {
                        let mut state = state.lock().unwrap();
                        state.epoch = epoch;
                        state.status = "connecting";
                    }
                    tx.send(Input::Reset(epoch)).await.unwrap();
                    while state.lock().unwrap().status != "running" {
                        tokio::task::yield_now().await;
                    }
                }
                tx.send(Input::Audio { pcm:vec![0;8000], position:if epoch == 0 { 10.0 } else { 120.0 }, rate:1.0, epoch }).await.unwrap();
                if epoch == 0 {
                    loop {
                        let received = {
                            let state = state.lock().unwrap();
                            state.events.iter().filter(|e| e["epoch"] == epoch).cloned().collect::<Vec<_>>()
                        };
                        if received.len() >= 2 {
                            assert_eq!(received[0]["text"], "真实链路");
                            assert_eq!(received[0]["id"], received[1]["id"]);
                            assert_eq!(received[0]["start"], 10.0);
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                }
            }
            state.lock().unwrap().status = "stopping";
            stop.notify_one();
            worker.await.unwrap().unwrap();
            provider.await.unwrap();
            let received = state.lock().unwrap().events.iter()
                .filter(|event| event["epoch"] == 1)
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(received.len(), 2);
            assert_eq!(received[0]["text"], "真实链路");
            assert_eq!(received[0]["id"], received[1]["id"]);
        }).await.expect("subtitle transport test timed out");
    });
}

#[test]
fn stopping_sessions_do_not_exhaust_four_session_cap() {
    let service = SubtitleService::default();
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    {
        let mut sessions = service.sessions.lock().unwrap();
        for i in 0..4 {
            let (tx, _rx) = mpsc::channel(1);
            sessions.insert(
                format!("stopping-{i}"),
                Session {
                    owner: "owner".into(),
                    input: tx,
                    stop: Arc::new(Notify::new()),
                    state: Arc::new(Mutex::new(State {
                        status: "stopping",
                        error: String::new(),
                        epoch: 0,
                        sequence: 0,
                        events: VecDeque::new(),
                        last_seen: Instant::now(),
                    })),
                    audio_source: None,
                    player_generation: None,
                    decode_active: Arc::new(AtomicBool::new(false)),
                },
            );
        }
    }
    // Attempting to start a 5th session must get past the 4-session cap (and fail
    // on missing credentials, NOT on "最多同时翻译四个网页").
    let err = service
        .dispatch(
            &core,
            &json!({
                "action": "start",
                "session_id": "fresh-session",
                "owner": "owner",
                "source": "auto",
                "target": "zh",
            }),
        )
        .unwrap_err();
    assert!(
        !err.contains("最多同时翻译四个网页"),
        "stopping sessions must not block new sessions: {err}"
    );
    // Resetting a stopping session must be rejected rather than resurrecting it.
    let reset_err = service
        .dispatch(
            &core,
            &json!({
                "action": "reset",
                "session_id": "stopping-0",
                "owner": "owner",
                "epoch": 2,
            }),
        )
        .unwrap_err();
    assert!(reset_err.contains("已停止"), "{reset_err}");
}

#[test]
fn poisoned_session_state_mutex_does_not_panic_poll_or_stop() {
    let service = SubtitleService::default();
    let core = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    let state = Arc::new(Mutex::new(State {
        status: "running",
        error: String::new(),
        epoch: 3,
        sequence: 1,
        events: VecDeque::from([json!({"type": "cue", "sequence": 1, "text": "ok"})]),
        last_seen: Instant::now(),
    }));
    let poison_target = state.clone();
    let _ = std::panic::catch_unwind(move || {
        let _guard = poison_target.lock().unwrap();
        panic!("inject poison");
    });
    assert!(state.lock().is_err());

    let (tx, _rx) = mpsc::channel(1);
    service.sessions.lock().unwrap().insert(
        "poisoned-session".into(),
        Session {
            owner: "owner".into(),
            input: tx,
            stop: Arc::new(Notify::new()),
            state: state.clone(),
            audio_source: None,
            player_generation: None,
            decode_active: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut decoder = Decoder::default();
    decoder.audio(8000, 0.0, 1.0);
    accept_event(
        &json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "u1", "transcript": "hello"}),
        &mut decoder,
        &state,
        3,
    )
    .unwrap();
    let polled = service
        .dispatch(
            &core,
            &json!({"action": "poll", "session_id": "poisoned-session", "owner": "owner", "after_sequence": 0}),
        )
        .unwrap();
    assert_eq!(polled["latest_sequence"], 2);
    let stopped = service
        .dispatch(
            &core,
            &json!({"action": "stop", "session_id": "poisoned-session", "owner": "owner"}),
        )
        .unwrap();
    assert_eq!(stopped["status"], "stopping");
}

#[test]
fn subtitle_websocket_connects_through_http_connect_proxy_and_fails_closed_on_invalid_manual() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let state = Arc::new(Mutex::new(State {
            status: "connecting",
            error: String::new(),
            epoch: 0,
            sequence: 0,
            events: VecDeque::new(),
            last_seen: Instant::now(),
        }));
        let invalid = connect_subtitle_websocket(
            "ws://127.0.0.1:9/realtime",
            "k",
            crate::net_policy::INVALID_MANUAL_PROXY,
            &state,
        )
        .await;
        assert_eq!(
            invalid.err().as_deref(),
            Some("手动代理模式未配置代理服务器地址")
        );

        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_server = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"session.updated"}).to_string().into(),
                ))
                .await
                .unwrap();
        });

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let used_proxy = Arc::new(AtomicBool::new(false));
        let used_flag = used_proxy.clone();
        let proxy_server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut client, _) = proxy_listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut b).await.unwrap();
                buf.push(b[0]);
            }
            let req = String::from_utf8_lossy(&buf);
            assert!(req.starts_with(&format!("CONNECT {ws_addr} HTTP/1.1")));
            used_flag.store(true, Ordering::SeqCst);
            let mut upstream = tokio::net::TcpStream::connect(ws_addr).await.unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        });

        let mut ws = connect_subtitle_websocket(
            &format!("ws://{ws_addr}/realtime"),
            "secret-key",
            &format!("http://{proxy_addr}"),
            &state,
        )
        .await
        .unwrap();
        let frame = ws.next().await.unwrap().unwrap();
        assert!(matches!(frame, Message::Text(_)));
        assert!(used_proxy.load(Ordering::SeqCst));
        let _ = ws.close(None).await;
        drop(ws);
        ws_server.await.unwrap();
        proxy_server.await.unwrap();
    });
}
