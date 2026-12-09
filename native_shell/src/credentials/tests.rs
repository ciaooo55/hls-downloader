use super::*;

#[test]
fn nested_replay_scope_restores_after_unwind() {
    with_replay_json("outer", || {
        let result = std::panic::catch_unwind(|| with_replay_json("inner", || panic!()));
        assert!(result.is_err());
        assert_eq!(scoped_replay_json(), "outer");
    });
    assert!(scoped_replay_json().is_empty());
}

#[test]
fn replay_selects_cookie_path_for_each_adaptive_media_request() {
    let json = r#"{"cookie":"page=wrong","request_contexts":{"https://cdn.test":{
        "cookie":"legacy=wrong","referer":"https://site.test/watch","cookies":[
            {"name":"session","value":"root","domain":"cdn.test","path":"/","hostOnly":true},
            {"name":"session","value":"chunks","domain":"cdn.test","path":"/chunks","hostOnly":true},
            {"name":"session","value":"init","domain":"cdn.test","path":"/init","hostOnly":true},
            {"name":"session","value":"foreign","domain":"other.test","path":"/","hostOnly":true},
            {"name":"expired","value":"no","domain":"cdn.test","path":"/","expirationDate":1}
        ]}}}"#;
    for (url, expected) in [
        (
            "https://cdn.test/chunks/1.ts?token=1",
            "session=chunks; session=root",
        ),
        (
            "https://cdn.test/init/video.mp4",
            "session=init; session=root",
        ),
        ("https://cdn.test/chunksevil/1.ts", "session=root"),
    ] {
        let mut headers = std::collections::BTreeMap::new();
        apply_replay_json_for(&mut headers, json, url);
        assert_eq!(headers.get("Cookie").map(String::as_str), Some(expected));
    }
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut headers,
        r#"{"request_contexts":{"https://cdn.test":{"cookie":"stale=1","cookies":[]}}}"#,
        "https://cdn.test/file",
    );
    assert!(!headers.contains_key("Cookie"));
}

#[test]
fn replay_cookie_snapshot_enforces_secure_and_host_only() {
    let cookies = serde_json::json!([
        {"name":"a","value":"1","domain":".cdn.test","path":"/","hostOnly":false},
        {"name":"b","value":"2","domain":"cdn.test","path":"/","hostOnly":true},
        {"name":"c","value":"3","domain":"cdn.test","path":"/","secure":true}
    ]);
    let cookies = cookies.as_array().unwrap();
    assert_eq!(
        replay_cookie_header(cookies, "http://cdn.test/file"),
        "a=1; b=2"
    );
    assert_eq!(
        replay_cookie_header(cookies, "https://sub.cdn.test/file"),
        "a=1"
    );
    assert_eq!(
        replay_cookie_header(cookies, "https://cdn.test/file"),
        "a=1; b=2; c=3"
    );
}

#[test]
fn replay_uses_directory_request_identity_without_leaking_manifest_token() {
    let json = r#"{"request_headers":{"Authorization":"Bearer manifest","X-Manifest":"private"},
        "request_contexts":{"https://cdn.test":{"cookies":[],"path_contexts":{
            "/init/":{"referer":"https://frame.test/player","origin":"","request_headers":{"Authorization":"Bearer init"}},
            "/chunks/":{"referer":"https://frame.test/player","origin":"https://frame.test","request_headers":{"X-Playback-Token":"chunks"}},
            "/chunks/audio/":{"referer":"https://frame.test/player","origin":"","request_headers":{"Authorization":"Bearer audio"}}
        }}}}"#;
    for (url, auth, token, origin) in [
        (
            "https://cdn.test/init/video.mp4",
            Some("Bearer init"),
            None,
            None,
        ),
        (
            "https://cdn.test/chunks/1.m4s",
            None,
            Some("chunks"),
            Some("https://frame.test"),
        ),
        (
            "https://cdn.test/chunks/audio/1.m4s",
            Some("Bearer audio"),
            None,
            None,
        ),
    ] {
        let mut headers = std::collections::BTreeMap::new();
        apply_replay_json_for(&mut headers, json, url);
        assert_eq!(headers.get("Authorization").map(String::as_str), auth);
        assert_eq!(headers.get("X-Playback-Token").map(String::as_str), token);
        assert_eq!(headers.get("Origin").map(String::as_str), origin);
        assert_eq!(
            headers.get("Referer").map(String::as_str),
            Some("https://frame.test/player")
        );
        assert!(!headers.contains_key("X-Manifest"));
    }
}

#[test]
fn replay_preserves_exact_media_identity_before_directory_defaults() {
    let json = bind_replay_source_url(
        r#"{"request_headers":{"Authorization":"Bearer manifest","X-Manifest":"private"},
            "request_contexts":{"https://cdn.test":{
                "cookies":[],"request_headers":{"Authorization":"Bearer origin"},
                "path_contexts":{"/media/":{"request_headers":{"Authorization":"Bearer directory"}}},
                "url_contexts":{
                    "https://cdn.test/media/main.m3u8":{"request_headers":{"Authorization":"Bearer video","X-Video":"video"}},
                    "https://cdn.test/media/audio.m3u8":{"request_headers":{"Authorization":"Bearer audio","X-Audio":"audio"}},
                    "https://cdn.test/media/videoplayback?track=video":{"request_headers":{"Authorization":"Bearer video","X-Video":"video"}},
                    "https://cdn.test/media/videoplayback?track=audio":{"request_headers":{"Authorization":"Bearer audio","X-Audio":"audio"}}
                }
            }}}"#,
        "https://cdn.test/media/main.m3u8",
    );
    let mut headers = std::collections::BTreeMap::new();
    for (url, authorization, video, audio) in [
        (
            "https://cdn.test/media/main.m3u8#player",
            "Bearer video",
            true,
            false,
        ),
        (
            "https://cdn.test/media/audio.m3u8",
            "Bearer audio",
            false,
            true,
        ),
        (
            "https://cdn.test/media/videoplayback?track=video",
            "Bearer video",
            true,
            false,
        ),
        (
            "https://cdn.test/media/videoplayback?track=audio",
            "Bearer audio",
            false,
            true,
        ),
        (
            "https://cdn.test/media/segment.m4s",
            "Bearer directory",
            false,
            false,
        ),
    ] {
        apply_replay_json_for(&mut headers, &json, url);
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some(authorization)
        );
        assert_eq!(headers.contains_key("X-Video"), video);
        assert_eq!(headers.contains_key("X-Audio"), audio);
        assert!(!headers.contains_key("X-Manifest"));
    }
    apply_replay_json_for(
        &mut headers,
        &json,
        "https://cdn.test/media/videoplayback?track=audio",
    );
    apply_replay_json_for(
        &mut headers,
        &json,
        "https://other.test/media/videoplayback?track=audio",
    );
    for name in ["Authorization", "X-Video", "X-Audio", "X-Manifest"] {
        assert!(!headers.contains_key(name));
    }
}

#[test]
fn replay_json_promotes_cookie_and_request_headers() {
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json(
        &mut headers,
        r#"{"cookie":"sid=1","referer":"https://site.test/","request_headers":{"User-Agent":"UA","authorization":"Bearer x"}}"#,
    );
    assert_eq!(headers.get("Cookie").unwrap(), "sid=1");
    assert_eq!(headers.get("Referer").unwrap(), "https://site.test/");
    assert_eq!(headers.get("User-Agent").unwrap(), "UA");
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer x");
}

#[test]
fn replay_json_uses_origin_scoped_cookie_for_cdn_url() {
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut headers,
        r#"{
            "cookie":"page=1",
            "referer":"https://site.test/watch",
            "request_contexts":{
                "https://cdn.test":{"cookie":"cdn=2","referer":"https://site.test/watch"}
            }
        }"#,
        "https://cdn.test/video.bin",
    );
    assert_eq!(headers.get("Cookie").unwrap(), "cdn=2");
    assert_eq!(headers.get("Referer").unwrap(), "https://site.test/watch");
}

#[test]
fn replay_json_does_not_send_page_cookie_to_scoped_cdn_without_cookie() {
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut headers,
        r#"{"cookie":"page=1","request_contexts":{"https://cdn.test":{"cookie":""}}}"#,
        "https://cdn.test/video.bin",
    );
    assert!(!headers.contains_key("Cookie"));
}

#[test]
fn ipv6_replay_keeps_literal_cookies_and_rejects_other_origins() {
    let replay = bind_replay_source_url(
        &serde_json::json!({"request_headers":{"Authorization":"Bearer ipv6"},
            "request_contexts":{"https://[::1]":{"cookies":[
                {"name":"one","value":"1","domain":"[0:0:0:0:0:0:0:1]","path":"/","hostOnly":true,"secure":true},
                {"name":"two","value":"2","domain":"::1","path":"/","hostOnly":true},
                {"name":"wrong","value":"3","domain":"[::2]","path":"/","hostOnly":false}
            ]}}}).to_string(),
        "https://[0:0:0:0:0:0:0:1]:443/start",
    );
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(&mut headers, &replay, "https://[::1]/file");
    assert_eq!(
        headers.get("Cookie").map(String::as_str),
        Some("one=1; two=2")
    );
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer ipv6")
    );
    for url in [
        "https://[::2]/file",
        "https://[::1]:444/file",
        "http://[::1]/file",
    ] {
        let mut headers = std::collections::BTreeMap::new();
        apply_replay_json_for(&mut headers, &replay, url);
        assert!(!headers.contains_key("Cookie"), "{url}");
        assert!(!headers.contains_key("Authorization"), "{url}");
    }
    let replay = serde_json::json!({
        "_task_url":"https://[::ffff:192.0.2.1]/start",
        "request_contexts":{"https://[::ffff:c000:201]":{"cookies":[
            {"name":"mapped","value":"1","domain":"[::ffff:192.0.2.1]","path":"/","hostOnly":true}
        ]}}
    })
    .to_string();
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(&mut headers, &replay, "https://[::ffff:c000:201]/file");
    assert_eq!(headers.get("Cookie").map(String::as_str), Some("mapped=1"));
}

#[test]
fn replay_json_keeps_base_request_headers_on_same_origin() {
    let replay = bind_replay_source_url(
        r#"{"cookie":"manifest=1","request_headers":{"authorization":"Bearer manifest","X-Playback":"same-origin"}}"#,
        "https://manifest.test/master.m3u8",
    );
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(&mut headers, &replay, "https://manifest.test/segment.ts");
    assert_eq!(
        headers.get("Cookie").map(String::as_str),
        Some("manifest=1")
    );
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer manifest")
    );
    assert_eq!(
        headers.get("X-Playback").map(String::as_str),
        Some("same-origin")
    );
}

#[test]
fn replay_json_does_not_send_base_request_headers_to_unscoped_cross_origin_child() {
    let replay = bind_replay_source_url(
        r#"{
            "cookie":"manifest=1",
            "referer":"https://page.test/watch",
            "origin":"https://page.test",
            "user_agent":"Browser UA",
            "request_headers":{
                "authorization":"Bearer manifest",
                "X-Playback":"secret",
                "X-Api-Key":"private"
            }
        }"#,
        "https://manifest.test/master.m3u8",
    );
    let mut headers =
        std::collections::BTreeMap::from([("X-Task-Header".to_string(), "task-owned".to_string())]);
    apply_replay_json_for(&mut headers, &replay, "https://cdn.test/segment.ts");
    assert!(!headers.contains_key("Cookie"));
    assert!(!headers.contains_key("Authorization"));
    assert!(!headers.contains_key("X-Playback"));
    assert!(!headers.contains_key("X-Api-Key"));
    assert_eq!(
        headers.get("X-Task-Header").map(String::as_str),
        Some("task-owned")
    );
    assert_eq!(
        headers.get("Referer").map(String::as_str),
        Some("https://page.test/watch")
    );
    assert_eq!(
        headers.get("Origin").map(String::as_str),
        Some("https://page.test")
    );
    assert_eq!(
        headers.get("User-Agent").map(String::as_str),
        Some("Browser UA")
    );
}

#[test]
fn scoped_context_filter_covers_cross_origin_redirect_handoff() {
    let replay = bind_replay_source_url(
        r#"{
            "referer":"https://page.test/watch",
            "request_headers":{"X-Api-Key":"source-secret"},
            "request_contexts":{
                "https://cdn.test":{
                    "referer":"https://page.test/watch",
                    "request_headers":{"X-Cdn-Token":"target-secret"}
                }
            }
        }"#,
        "https://manifest.test/master.m3u8",
    );
    let mut headers = std::collections::BTreeMap::from([
        ("Referer".to_string(), "https://page.test/watch".to_string()),
        ("X-Api-Key".to_string(), "source-secret".to_string()),
    ]);
    apply_scoped_request_context(&mut headers, &replay, "https://cdn.test/redirected.ts");
    assert!(!headers.contains_key("X-Api-Key"));
    assert_eq!(
        headers.get("X-Cdn-Token").map(String::as_str),
        Some("target-secret")
    );
    assert_eq!(
        headers.get("Referer").map(String::as_str),
        Some("https://page.test/watch")
    );
}

#[test]
fn scoped_context_filter_drops_previous_origin_headers_on_redirect_chain() {
    let replay = bind_replay_source_url(
        r#"{
            "request_contexts":{
                "https://cdn-a.test":{
                    "request_headers":{"X-Cdn-A-Token":"a-secret"}
                },
                "https://cdn-b.test":{
                    "request_headers":{"X-Cdn-B-Token":"b-secret"}
                }
            }
        }"#,
        "https://manifest.test/master.m3u8",
    );
    let mut headers =
        std::collections::BTreeMap::from([("X-Task-Header".to_string(), "task-owned".to_string())]);
    apply_scoped_request_context(&mut headers, &replay, "https://cdn-a.test/first.ts");
    assert_eq!(
        headers.get("X-Cdn-A-Token").map(String::as_str),
        Some("a-secret")
    );
    apply_scoped_request_context(&mut headers, &replay, "https://cdn-b.test/second.ts");
    assert!(!headers.contains_key("X-Cdn-A-Token"));
    assert_eq!(
        headers.get("X-Cdn-B-Token").map(String::as_str),
        Some("b-secret")
    );
    assert_eq!(
        headers.get("X-Task-Header").map(String::as_str),
        Some("task-owned")
    );
}

#[test]
fn scoped_context_filter_clears_previous_origin_on_return_to_source() {
    let replay = bind_replay_source_url(
        r#"{
            "request_contexts":{
                "https://cdn.test":{
                    "request_headers":{"X-Cdn-Token":"cdn-secret"}
                }
            }
        }"#,
        "https://manifest.test/master.m3u8",
    );
    let mut headers = std::collections::BTreeMap::from([
        ("X-Cdn-Token".to_string(), "cdn-secret".to_string()),
        ("X-Task-Header".to_string(), "task-owned".to_string()),
    ]);
    apply_scoped_request_context(&mut headers, &replay, "https://manifest.test/return.ts");
    assert!(!headers.contains_key("X-Cdn-Token"));
    assert_eq!(
        headers.get("X-Task-Header").map(String::as_str),
        Some("task-owned")
    );
}

#[test]
fn exact_scoped_context_clears_base_identity_and_restores_target_headers() {
    let replay = bind_replay_source_url(
        r#"{
            "cookie":"page=1",
            "referer":"https://page.test/watch",
            "origin":"https://page.test",
            "request_headers":{
                "authorization":"Bearer page",
                "X-Playback":"page-secret"
            },
            "request_contexts":{
                "https://cdn.test":{
                    "cookie":"",
                    "referer":"",
                    "origin":"",
                    "request_headers":{
                        "authorization":"Bearer cdn",
                        "X-Playback":"cdn-scoped",
                        "X-Cdn-Token":"cdn-only"
                    }
                }
            }
        }"#,
        "https://manifest.test/master.m3u8",
    );
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json_for(&mut headers, &replay, "https://cdn.test/segment.ts");
    assert!(!headers.contains_key("Cookie"));
    assert!(!headers.contains_key("Referer"));
    assert!(!headers.contains_key("Origin"));
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer cdn")
    );
    assert_eq!(
        headers.get("X-Playback").map(String::as_str),
        Some("cdn-scoped")
    );
    assert_eq!(
        headers.get("X-Cdn-Token").map(String::as_str),
        Some("cdn-only")
    );
}

#[test]
fn browser_page_identity_is_fallback_and_exact_origin_context_wins() {
    let replay = r#"{
        "cookie":"page=1",
        "referer":"https://site.test/watch/42",
        "origin":"https://site.test",
        "user_agent":"Browser UA",
        "request_contexts":{
            "https://cdn.test":{
                "cookie":"cdn=2",
                "referer":"https://embed.test/player",
                "origin":"https://embed.test",
                "user_agent":"Browser UA"
            }
        }
    }"#;
    let mut page_headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut page_headers,
        replay,
        "https://site.test/download/file.mp4",
    );
    assert_eq!(
        page_headers.get("Referer").unwrap(),
        "https://site.test/watch/42"
    );
    assert_eq!(page_headers.get("Origin").unwrap(), "https://site.test");
    assert_eq!(page_headers.get("Cookie").unwrap(), "page=1");

    let mut cdn_headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut cdn_headers,
        replay,
        "https://cdn.test/video/segment-1.m4s",
    );
    assert_eq!(
        cdn_headers.get("Referer").unwrap(),
        "https://embed.test/player"
    );
    assert_eq!(cdn_headers.get("Origin").unwrap(), "https://embed.test");
    assert_eq!(cdn_headers.get("Cookie").unwrap(), "cdn=2");
}

#[test]
fn replay_json_drops_crlf_header_names_and_hop_by_hop() {
    let mut headers = std::collections::BTreeMap::new();
    apply_replay_json(
        &mut headers,
        r#"{"request_headers":{"X-Foo\r\nCookie":"stolen=1","Transfer-Encoding":"chunked","X-Trace":"ok"}}"#,
    );
    assert!(!headers.contains_key("Cookie"));
    assert!(headers
        .keys()
        .all(|key| !key.eq_ignore_ascii_case("transfer-encoding")));
    assert_eq!(headers.get("X-Trace").unwrap(), "ok");
    assert!(headers
        .keys()
        .all(|key| !key.contains('\r') && !key.contains('\n')));
}

#[test]
fn with_replay_json_restores_previous_scope() {
    with_replay_json("outer", || {
        assert_eq!(scoped_replay_json(), "outer");
        with_replay_json("inner", || {
            assert_eq!(scoped_replay_json(), "inner");
        });
        assert_eq!(scoped_replay_json(), "outer");
    });
    assert!(scoped_replay_json().is_empty());
}

#[test]
fn overwrite_replay_cookie_replaces_cookie_strips_cookies_array_and_scopes_to_origin() {
    let mut context: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(serde_json::json!({
            "cookie": "sid=stale-top",
            "cookies": [{"name": "sid", "value": "stale-array"}],
            "request_headers": {
                "cookie": "sid=stale-lower",
                "Authorization": "Bearer keep-token"
            },
            "request_contexts": {
                "https://cdn.test": {
                    "cookie": "sid=stale-cdn",
                    "cookies": ["sid=stale-cdn-array"],
                    "request_headers": {
                        "Cookie": "sid=stale-cdn-hdr",
                        "X-Cdn-Flag": "keep"
                    },
                    "path_contexts": {
                        "/vod/": {
                            "cookie": "sid=stale-path",
                            "cookies": ["sid=stale-path-array"],
                            "request_headers": {
                                "cookie": "sid=stale-path-hdr",
                                "X-Path-Flag": "keep-path"
                            }
                        }
                    }
                },
                "https://other.test": {
                    "cookie": "other=untouched",
                    "cookies": [{
                        "name": "other",
                        "value": "untouched",
                        "domain": "other.test",
                        "path": "/"
                    }]
                }
            }
        }))
        .expect("build replay map");

    let mut existing_headers = match context.remove("request_headers") {
        Some(serde_json::Value::Object(map)) => map,
        _ => panic!("expected request_headers object"),
    };
    let mut incoming = serde_json::Map::new();
    incoming.insert(
        "Cookie".into(),
        serde_json::Value::String("sid=fresh".into()),
    );
    merge_protected_headers(&mut existing_headers, incoming);
    assert_eq!(existing_headers.len(), 2);
    assert!(existing_headers.get("cookie").is_none());
    assert_eq!(
        existing_headers.get("Cookie").and_then(|v| v.as_str()),
        Some("sid=fresh")
    );
    context.insert(
        "request_headers".into(),
        serde_json::Value::Object(existing_headers),
    );

    overwrite_replay_cookie(&mut context, "https://cdn.test/vod/seg-01.m4s", "sid=fresh");
    assert!(context.get("cookies").is_none());
    assert_eq!(
        context.get("cookie").and_then(|v| v.as_str()),
        Some("sid=fresh")
    );

    let replay_json = serde_json::Value::Object(context).to_string();
    let mut cdn_headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut cdn_headers,
        &replay_json,
        "https://cdn.test/vod/seg-01.m4s",
    );
    assert_eq!(
        cdn_headers.get("Cookie").map(String::as_str),
        Some("sid=fresh")
    );
    assert_eq!(
        cdn_headers.get("X-Path-Flag").map(String::as_str),
        Some("keep-path")
    );

    let mut root_headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut root_headers,
        &replay_json,
        "https://cdn.test/root/seg-01.m4s",
    );
    assert_eq!(
        root_headers.get("Cookie").map(String::as_str),
        Some("sid=fresh")
    );
    assert_eq!(
        root_headers.get("X-Cdn-Flag").map(String::as_str),
        Some("keep")
    );

    let mut other_headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut other_headers,
        &replay_json,
        "https://other.test/media/seg.ts",
    );
    assert_eq!(
        other_headers.get("Cookie").map(String::as_str),
        Some("other=untouched")
    );
}

#[test]
fn overwrite_replay_headers_updates_scoped_path_and_url_contexts_without_cross_origin_bleed() {
    let mut context = serde_json::json!({
        "request_headers": {
            "authorization": "Bearer stale-top"
        },
        "request_contexts": {
            "https://cdn.test": {
                "request_headers": {
                    "Authorization": "Bearer stale-origin",
                    "X-Keep": "origin-keep"
                },
                "path_contexts": {
                    "/vod/": {
                        "request_headers": {
                            "Authorization": "Bearer stale-path",
                            "X-Path-Keep": "path-keep"
                        }
                    }
                },
                "url_contexts": {
                    "https://cdn.test/vod/master.m3u8": {
                        "request_headers": {
                            "authorization": "Bearer stale-url"
                        }
                    }
                }
            },
            "https://other.test": {
                "request_headers": {
                    "Authorization": "Bearer other-origin"
                }
            }
        }
    })
    .as_object()
    .unwrap()
    .clone();

    let mut updates = serde_json::Map::new();
    updates.insert(
        "Authorization".into(),
        serde_json::Value::String("Bearer fresh-override".into()),
    );
    updates.insert(
        "X-Api-Key".into(),
        serde_json::Value::String("key-2026".into()),
    );
    overwrite_replay_headers(&mut context, "https://cdn.test/vod/master.m3u8", &updates);

    let replay_json = bind_replay_source_url(
        &serde_json::Value::Object(context).to_string(),
        "https://cdn.test/vod/master.m3u8",
    );
    for target in [
        "https://cdn.test/vod/master.m3u8",
        "https://cdn.test/vod/seg-01.ts",
        "https://cdn.test/other/seg-01.ts",
    ] {
        let mut headers = std::collections::BTreeMap::new();
        apply_replay_json_for(&mut headers, &replay_json, target);
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer fresh-override"),
            "target={target}"
        );
        assert_eq!(
            headers.get("X-Api-Key").map(String::as_str),
            Some("key-2026"),
            "target={target}"
        );
    }
    let mut other_headers = std::collections::BTreeMap::new();
    apply_replay_json_for(
        &mut other_headers,
        &replay_json,
        "https://other.test/live/seg.ts",
    );
    assert_eq!(
        other_headers.get("Authorization").map(String::as_str),
        Some("Bearer other-origin")
    );
    assert!(!other_headers.contains_key("X-Api-Key"));
}
