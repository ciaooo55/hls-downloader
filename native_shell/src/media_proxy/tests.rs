use super::*;
use crate::playback::MediaServer;
use serde_json::json;
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[test]
fn manifest_sniff_and_rewrite_preserve_utf8_hls_headers() {
    assert_eq!(
        manifest_kind("https://cdn.test/live", "", b"#EXTM3U\n#\xe4"),
        Some("hls")
    );
    let rewritten = rewrite_hls("\u{feff}#EXTM3U\nseg.ts", "https://cdn.test/live", |_| {
        Ok("/local".into())
    })
    .unwrap();
    assert_eq!(rewritten, "#EXTM3U\n/local\n");
}

#[test]
fn expanded_dash_template_has_a_byte_limit() {
    assert!(
        expand_template("$RepresentationID$$RepresentationID$", |_| Ok(
            "v".repeat(9_000)
        ))
        .is_err()
    );
}

struct Upstream {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

fn read_headers(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
        assert!(head.len() < 64 * 1024);
    }
    String::from_utf8(head).unwrap()
}

impl Upstream {
    fn start(handler: impl Fn(&str) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_requests, thread_stop) = (Arc::clone(&requests), Arc::clone(&stop));
        let worker = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                let request = read_headers(&mut stream);
                thread_requests.lock().unwrap().push(request.clone());
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let _ = stream.write_all(handler(&request).as_bytes());
            }
        });
        Self {
            address,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn reply(kind: &str, body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

fn request(server: &MediaServer, method: &str, path: &str, headers: &str) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    stream
        .write_all(
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n").as_bytes(),
        )
        .unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    let result = String::from_utf8(bytes).unwrap();
    let (head, body) = result.split_once("\r\n\r\n").unwrap();
    (head.to_string(), body.to_string())
}

fn mount(server: &MediaServer, url: &str, context: serde_json::Value) {
    let replay = crate::credentials::bind_replay_source_url(&context.to_string(), url);
    let mut spec = TaskSpec {
        url: url.into(),
        ..Default::default()
    };
    crate::apply_replay_json_for(&mut spec.headers, &replay, url);
    server.mount_proxy("test", spec, replay).unwrap();
}

#[test]
fn hls_proxy_keeps_credentials_on_master_children_keys_and_byte_ranges() {
    let keys = Upstream::start(|_| reply("application/octet-stream", "private-key"));
    let key_url = keys.url("/keys/k");
    let source = Upstream::start(move |req| {
        if req.starts_with("GET /master.m3u8") {
            reply("application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=100,AUDIO=\"a\"\nvideo.m3u8\n")
        } else if req.starts_with("GET /video.m3u8") {
            reply("application/vnd.apple.mpegurl", &format!("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"{key_url}\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@0\npart.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:4\npart.mp4\n#EXT-X-ENDLIST\n"))
        } else if req.starts_with("GET /audio.m3u8") {
            reply(
                "application/vnd.apple.mpegurl",
                "#EXTM3U\n#EXTINF:1,\naudio.aac\n#EXT-X-ENDLIST\n",
            )
        } else {
            reply("video/mp4", "fragment")
        }
    });
    let server = MediaServer::start_local().unwrap();
    let url = source.url("/master.m3u8?token=signed");
    let source_origin = crate::credentials::request_origin(&url);
    let keys_origin = crate::credentials::request_origin(&keys.url("/keys/k"));
    mount(
        &server,
        &url,
        json!({
            "cookie":"session=source", "referer":"https://page.test/player", "user_agent":"Browser-Cast-Test",
            "request_headers":{"Authorization":"Bearer master", "If-None-Match":"stale"},
            "request_contexts":{
                source_origin:{"cookie":"session=source", "referer":"https://page.test/player", "url_contexts":{
                    source.url("/video.m3u8?token=signed"):{"referer":"https://page.test/player", "request_headers":{"Authorization":"Bearer video"}},
                    source.url("/audio.m3u8?token=signed"):{"referer":"https://page.test/player", "request_headers":{"Authorization":"Bearer audio"}}
                }},
                keys_origin:{"cookie":"session=key", "request_headers":{"Authorization":"Bearer key"}}
            }
        }),
    );
    let (head, master) = request(&server, "GET", "/media/test", "Cookie: injected=1\r\n");
    assert!(head.starts_with("HTTP/1.1 200"));
    assert!(
        !master.contains("signed") && !master.contains("Bearer") && !master.contains("127.0.0.1")
    );
    let video = master
        .lines()
        .find(|line| line.starts_with("/media/"))
        .unwrap();
    let (_, media) = request(&server, "GET", video, "");
    let uris: Vec<_> = media
        .lines()
        .filter_map(|line| {
            line.split_once("URI=\"")
                .map(|(_, value)| value.split('"').next().unwrap())
        })
        .collect();
    assert_eq!(request(&server, "GET", uris[0], "").1, "private-key");
    assert_eq!(request(&server, "GET", uris[1], "").1, "fragment");
    let parts: Vec<_> = media
        .lines()
        .filter(|line| line.starts_with("/media/"))
        .collect();
    assert_eq!(parts[0], parts[1], "implicit byte ranges need a stable URL");
    assert!(media.contains("#EXT-X-BYTERANGE:4@0\n") && media.contains("#EXT-X-BYTERANGE:4\n"));
    let audio = master
        .split_once("URI=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert!(request(&server, "GET", audio, "").1.contains("#EXTM3U"));
    let logs = source.requests.lock().unwrap();
    assert!(
        logs[0].contains("Cookie: session=source")
            && logs[0].contains("Authorization: Bearer master")
    );
    assert!(logs[1].contains("Authorization: Bearer video"));
    assert!(logs.last().unwrap().contains("Authorization: Bearer audio"));
    assert!(logs
        .iter()
        .all(|r| !r.contains("injected") && !r.to_ascii_lowercase().contains("if-none-match")));
    assert!(logs
        .iter()
        .all(|r| r.contains("Referer: https://page.test/player")
            && r.contains("User-Agent: Browser-Cast-Test")));
    let log = &keys.requests.lock().unwrap()[0];
    assert!(log.contains("Cookie: session=key") && log.contains("Authorization: Bearer key"));
    assert!(!log.contains("session=source") && !log.contains("Bearer master"));
}

#[test]
fn ll_hls_proxy_preserves_reload_directives_and_exact_request_identities() {
    let source = Upstream::start(|req| {
        if req.starts_with("GET /master.m3u8") {
            reply("application/vnd.apple.mpegurl", "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"live?track=audio&token=audio\"\n#EXT-X-STREAM-INF:BANDWIDTH=100,AUDIO=\"a\"\nlive?track=video&token=a%2Fb+z\n")
        } else if req.starts_with("GET /live?") {
            let skip = if req.contains("_HLS_skip=v2") {
                "#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n"
            } else {
                ""
            };
            reply("application/vnd.apple.mpegurl", &format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=24\n#EXT-X-PART-INF:PART-TARGET=0.5\n{skip}#EXT-X-PART:DURATION=0.5,URI=\"part.m4s\"\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"next.m4s\"\n"))
        } else {
            reply("video/mp4", "live-fragment")
        }
    });
    let server = MediaServer::start_local().unwrap();
    let root = source.url("/master.m3u8?token=root&_HLS_msn=7");
    let video = source.url("/live?track=video&token=a%2Fb+z");
    let audio = source.url("/live?track=audio&token=audio");
    let origin = crate::credentials::request_origin(&root);
    mount(
        &server,
        &root,
        json!({
            "request_headers":{"Authorization":"Bearer root"},
            "request_contexts":{origin:{"cookie":"session=private", "request_headers":{"Authorization":"Bearer wrong"}, "url_contexts":{
                root.clone():{"request_headers":{"Authorization":"Bearer master"}},
                video:{"request_headers":{"Authorization":"Bearer video"}},
                audio:{"request_headers":{"Authorization":"Bearer audio"}}
            }}}
        }),
    );
    let (head, master) = request(&server, "GET", "/media/test/index.m3u8", "");
    assert!(head.starts_with("HTTP/1.1 200"));
    assert!(!master.contains("token=") && !master.contains("Bearer"));
    let video_route = master
        .lines()
        .find(|line| line.starts_with("/media/"))
        .unwrap();
    let audio_route = master
        .split_once("URI=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let (_, full) = request(&server, "GET", video_route, "");
    let (_, delta) = request(&server, "GET", &format!("{video_route}?token=forged&url=http://outside.invalid/x&_HLS_skip=v2&_HLS_part=2&_HLS_msn=12"), "Cookie: forged=1\r\nAuthorization: Bearer forged\r\n");
    assert!(delta.contains("#EXT-X-SKIP:SKIPPED-SEGMENTS=2"));
    assert!(delta.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES"));
    let part = |text: &str| {
        text.split_once("URI=\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        part(&full),
        part(&delta),
        "reloads must retain stable fragment routes"
    );
    assert_eq!(
        request(&server, "GET", &part(&delta), "").1,
        "live-fragment"
    );
    assert!(request(
        &server,
        "GET",
        &format!("{audio_route}?_HLS_msn=12&_HLS_skip=YES"),
        ""
    )
    .1
    .contains("#EXTM3U"));
    let logs = source.requests.lock().unwrap();
    assert!(logs[0].starts_with("GET /master.m3u8?token=root HTTP/1.1\r\n"));
    assert!(logs[0].contains("Authorization: Bearer master"));
    assert!(logs[2].starts_with(
        "GET /live?track=video&token=a%2Fb+z&_HLS_msn=12&_HLS_part=2&_HLS_skip=v2 HTTP/1.1\r\n"
    ));
    assert!(
        logs[1].contains("Authorization: Bearer video")
            && logs[2].contains("Authorization: Bearer video")
    );
    assert!(logs[3].starts_with("GET /part.m4s?token=a%2Fb+z HTTP/1.1\r\n"));
    assert!(logs[4]
        .starts_with("GET /live?track=audio&token=audio&_HLS_msn=12&_HLS_skip=YES HTTP/1.1\r\n"));
    assert!(logs[4].contains("Authorization: Bearer audio"));
    assert_eq!(logs.len(), 5);
    assert!(logs
        .iter()
        .all(|req| req.contains("Cookie: session=private")
            && !req.contains("forged")
            && !req.contains("outside.invalid")));
}

#[test]
fn ll_hls_proxy_rejects_invalid_directives_before_contacting_upstream() {
    let source = Upstream::start(|_| reply("application/vnd.apple.mpegurl", "#EXTM3U\n"));
    let server = MediaServer::start_local().unwrap();
    mount(&server, &source.url("/live.m3u8?token=private"), json!({}));
    for query in [
        "_HLS_part=1",
        "_HLS_msn=-1",
        "_HLS_msn=18446744073709551616",
        "_HLS_msn=1&_HLS_msn=2",
        "_HLS_msn=1&_HLS_part=bad",
        "_HLS_skip=NO",
    ] {
        let (head, _) = request(
            &server,
            "GET",
            &format!("/media/test/index.m3u8?{query}"),
            "",
        );
        assert!(head.starts_with("HTTP/1.1 400"), "{query}: {head}");
    }
    assert!(source.requests.lock().unwrap().is_empty());
}

#[test]
fn ll_hls_proxy_preserves_upstream_reload_error_status_without_private_body() {
    let source = Upstream::start(|req| {
        let status = if req.contains("_HLS_msn=999") {
            400
        } else {
            503
        };
        format!("HTTP/1.1 {status} Reload\r\nContent-Length: 7\r\nConnection: close\r\n\r\nprivate")
    });
    let server = MediaServer::start_local().unwrap();
    mount(&server, &source.url("/live.m3u8"), json!({}));
    for (msn, status) in [(999, 400), (1000, 503)] {
        let (head, body) = request(
            &server,
            "GET",
            &format!("/media/test/index.m3u8?_HLS_msn={msn}"),
            "",
        );
        assert!(head.starts_with(&format!("HTTP/1.1 {status}")), "{head}");
        assert!(body.is_empty());
    }
    assert_eq!(source.requests.lock().unwrap().len(), 2);
}

#[test]
fn media_proxy_forwards_range_and_head_without_body_or_redirect() {
    let upstream = Upstream::start(|req| {
        assert!(req.contains("Range: bytes=3-6"));
        let body = if req.starts_with("HEAD ") { "" } else { "3456" };
        format!("HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 3-6/10\r\nContent-Length: 4\r\nAccept-Ranges: bytes\r\n\r\n{body}")
    });
    let server = MediaServer::start_local().unwrap();
    mount(
        &server,
        &upstream.url("/video.mp4"),
        json!({"cookie":"sid=secret"}),
    );
    for method in ["GET", "HEAD"] {
        let (head, body) = request(&server, method, "/media/test", "Range: bytes=3-6\r\n");
        assert!(head.starts_with("HTTP/1.1 206") && head.contains("Content-Range: bytes 3-6/10"));
        assert!(
            head.contains("Content-Length: 4")
                && !head.contains("secret")
                && !head.contains("Location:")
        );
        assert_eq!(body, if method == "HEAD" { "" } else { "3456" });
    }
    let (head, _) = request(&server, "POST", "/media/test", "");
    assert!(head.starts_with("HTTP/1.1 405"));
    let (head, _) = request(&server, "GET", "/media/test/r/999/http://evil.test", "");
    assert!(head.starts_with("HTTP/1.1 404"));
    assert_eq!(upstream.requests.lock().unwrap().len(), 2);
}

#[test]
fn media_proxy_redirect_uses_final_manifest_base_and_scoped_credentials() {
    let target = Upstream::start(|req| {
        if req.starts_with("GET /final/part.ts ") {
            reply("video/mp2t", "redirect-fragment")
        } else {
            reply(
                "application/vnd.apple.mpegurl",
                "#EXTM3U\n#EXTINF:1,\npart.ts\n#EXT-X-ENDLIST\n",
            )
        }
    });
    let target_url = target.url("/final/index.m3u8");
    let source = Upstream::start(move |_| {
        format!("HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\n\r\n")
    });
    let server = MediaServer::start_local().unwrap();
    mount(
        &server,
        &source.url("/entry"),
        json!({"cookie":"source=private", "request_headers":{"Authorization":"Bearer private"}}),
    );
    let (_, text) = request(&server, "GET", "/media/test", "");
    assert!(text.contains("/media/test/r/"));
    let part = text
        .lines()
        .find(|line| line.starts_with("/media/"))
        .unwrap();
    assert_eq!(request(&server, "GET", part, "").1, "redirect-fragment");
    let log = &target.requests.lock().unwrap()[0];
    assert!(
        !log.to_ascii_lowercase().contains("cookie:")
            && !log.to_ascii_lowercase().contains("authorization:")
    );
}

#[test]
fn dash_proxy_flattens_inherited_templates_and_preserves_timeline_and_ranges() {
    let text = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"><BaseURL>https://cdn.test/root/</BaseURL><Period><BaseURL>period/</BaseURL><AdaptationSet><SegmentTemplate timescale="1000" media="$RepresentationID$/$Number%05d$-$Time$.m4s" initialization="$RepresentationID$/init.mp4"><SegmentTimeline><S t="30" d="1000" r="2"/></SegmentTimeline></SegmentTemplate><Representation id="v" bandwidth="900"><BaseURL>video/</BaseURL><SegmentTemplate startNumber="7"/></Representation><Representation id="a" bandwidth="100"><BaseURL>audio/</BaseURL></Representation></AdaptationSet><AdaptationSet><SegmentList duration="2"><Initialization sourceURL="init.mp4" range="0-9"/><SegmentURL media="part.mp4" mediaRange="10-19"/><SegmentURL media="part.mp4" mediaRange="20-29"/></SegmentList><Representation id="l"><BaseURL>list/</BaseURL></Representation></AdaptationSet><AdaptationSet><Representation id="single"><BaseURL>movie.mp4</BaseURL><SegmentBase indexRange="100-199"><Initialization range="0-99"/></SegmentBase></Representation></AdaptationSet></Period></MPD>"#;
    let proxy = MediaProxy::new(
        TaskSpec {
            url: "https://entry.test/main.mpd".into(),
            ..Default::default()
        },
        String::new(),
    )
    .unwrap();
    let rewritten = rewrite_dash(text, "https://entry.test/main.mpd", |url, is_template| {
        if is_template {
            proxy.route_template("/media/test", url)
        } else {
            proxy.route_literal("/media/test", url)
        }
    })
    .unwrap();
    assert!(!rewritten.contains("cdn.test") && !rewritten.contains("entry.test"));
    let doc = roxmltree::Document::parse(&rewritten).unwrap();
    for (id, directory) in [("v", "video"), ("a", "audio")] {
        let rep = doc
            .descendants()
            .find(|n| n.attribute("id") == Some(id))
            .unwrap();
        let template = rep
            .children()
            .find(|n| n.has_tag_name(("urn:mpeg:dash:schema:mpd:2011", "SegmentTemplate")))
            .unwrap();
        assert_eq!(template.attribute("timescale"), Some("1000"));
        assert!(template
            .descendants()
            .any(|n| n.attribute("t") == Some("30")));
        let local = template
            .attribute("media")
            .unwrap()
            .replace("$Number$", "7")
            .replace("$Time$", "30");
        assert_eq!(
            proxy
                .source(local.strip_prefix("/media/test/").unwrap())
                .unwrap(),
            format!("https://cdn.test/root/period/{directory}/{id}/00007-30.m4s")
        );
    }
    assert!(
        rewritten.contains("mediaRange=\"10-19\"") && rewritten.contains("mediaRange=\"20-29\"")
    );
    assert!(rewritten.contains("indexRange=\"100-199\"") && rewritten.contains("range=\"0-99\""));
    assert!(proxy.source("r/1/../../http://other.test").is_err());
    assert!(rewrite_dash(
        r#"<MPD xmlns:xlink="http://www.w3.org/1999/xlink"><Period xlink:href="https://other.test"/></MPD>"#,
        "https://cdn.test/a.mpd",
        |url, _| Ok(url),
    )
    .is_err());
}

#[test]
fn literal_hls_and_dash_urls_preserve_dollar_and_double_dollar_verbatim() {
    let proxy = MediaProxy::new(
        TaskSpec {
            url: "https://cdn.test/live.m3u8".into(),
            ..Default::default()
        },
        String::new(),
    )
    .unwrap();
    let hls = "#EXTM3U\n#EXTINF:4,\nhttps://cdn.test/seg$1$$token=a$b.ts\n";
    let rewritten_hls = rewrite_hls(hls, "https://cdn.test/live.m3u8", |url| {
        proxy.route_literal("/media/p", url)
    })
    .unwrap();
    let local_line = rewritten_hls
        .lines()
        .find(|line| line.starts_with("/media/p/"))
        .unwrap();
    assert_eq!(
        proxy
            .source(local_line.strip_prefix("/media/p/").unwrap())
            .unwrap(),
        "https://cdn.test/seg$1$$token=a$b.ts"
    );

    let dash = r#"<MPD><Period><AdaptationSet><SegmentList duration="2"><SegmentURL media="https://cdn.test/lit$$part$x.m4s"/></SegmentList><Representation id="v" bandwidth="100"/></AdaptationSet></Period></MPD>"#;
    let rewritten_dash = rewrite_dash(dash, "https://cdn.test/a.mpd", |url, is_template| {
        if is_template {
            proxy.route_template("/media/p", url)
        } else {
            proxy.route_literal("/media/p", url)
        }
    })
    .unwrap();
    let doc = roxmltree::Document::parse(&rewritten_dash).unwrap();
    let seg_url = doc
        .descendants()
        .find(|n| n.has_tag_name("SegmentURL"))
        .unwrap()
        .attribute("media")
        .unwrap();
    assert_eq!(
        proxy
            .source(seg_url.strip_prefix("/media/p/").unwrap())
            .unwrap(),
        "https://cdn.test/lit$$part$x.m4s"
    );
}

#[test]
fn media_proxy_streams_before_upstream_finishes_and_unmount_interrupts_a_stall() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (release, hold) = mpsc::channel();
    let (ready, waiting) = mpsc::channel();
    let upstream = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 1000000\r\n\r\n",
            )
            .unwrap();
        stream.write_all(&[b'x'; 4096]).unwrap();
        ready.send(()).unwrap();
        hold.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let server = MediaServer::start_local().unwrap();
    mount(&server, &format!("http://{address}/movie.mp4"), json!({}));
    let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client
        .write_all(b"GET /media/test HTTP/1.1\r\n\r\n")
        .unwrap();
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(read_headers(&mut client).starts_with("HTTP/1.1 200"));
    let mut first = [0; 4096];
    client.read_exact(&mut first).unwrap();
    assert_eq!(first, [b'x'; 4096]);
    assert!(server.unmount("test"));
    let mut remainder = Vec::new();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let closed = client.read_to_end(&mut remainder);
    release.send(()).unwrap();
    upstream.join().unwrap();
    // Unmount aborts the active response; Windows may report RST instead
    // of EOF. A read timeout would still mean cancellation failed.
    assert!(
        closed.is_ok()
            || matches!(&closed, Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset),
        "{closed:?}"
    );
    assert!(remainder.is_empty());
    assert!(request(&server, "GET", "/media/test", "")
        .0
        .starts_with("HTTP/1.1 404"));
}

#[test]
fn media_proxy_releases_stalled_upstream_when_receiver_disconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (closed, observed) = mpsc::channel();
    let upstream = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\nContent-Type: video/mp4\r\n\r\n",
            )
            .unwrap();
        stream.write_all(&[b'x'; 4096]).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        closed
            .send(matches!(stream.read(&mut [0u8; 1]), Ok(0)))
            .unwrap();
    });
    let server = MediaServer::start_local().unwrap();
    mount(&server, &format!("http://{address}/movie.mp4"), json!({}));
    let mut receiver = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    receiver
        .write_all(b"GET /media/test HTTP/1.1\r\n\r\n")
        .unwrap();
    assert!(read_headers(&mut receiver).starts_with("HTTP/1.1 200"));
    let mut bytes = [0; 4096];
    receiver.read_exact(&mut bytes).unwrap();
    drop(receiver);
    assert!(observed.recv_timeout(Duration::from_secs(3)).unwrap());
    upstream.join().unwrap();
}

#[cfg(windows)]
#[test]
fn media_proxy_finishes_while_a_child_process_is_running() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (finish, wait_for_child) = mpsc::channel();
    let upstream = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_headers(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4097\r\nContent-Type: video/mp4\r\n\r\n",
            )
            .unwrap();
        stream.write_all(&[b'x'; 4096]).unwrap();
        if wait_for_child.recv_timeout(Duration::from_secs(10)).is_ok() {
            stream.write_all(b"!").unwrap();
        }
    });
    let server = MediaServer::start_local().unwrap();
    mount(&server, &format!("http://{address}/movie.mp4"), json!({}));
    let mut receiver = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    receiver
        .write_all(b"GET /media/test HTTP/1.1\r\n\r\n")
        .unwrap();
    assert!(read_headers(&mut receiver).starts_with("HTTP/1.1 200"));

    // The open stdin keeps the child alive until after the proxy should close.
    let mut child = Command::new("cmd.exe")
        .args(["/d", "/q", "/c", "set /p hold="])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .unwrap();
    let sent = finish.send(());
    let mut body = Vec::new();
    let closed = receiver.read_to_end(&mut body);
    let child_status = child.try_wait();
    let _ = child.kill();
    let _ = child.wait();
    upstream.join().unwrap();

    sent.unwrap();
    assert!(child_status.unwrap().is_none());
    closed.unwrap();
    assert_eq!(body.len(), 4097);
    assert_eq!(body[4096], b'!');
}

#[test]
fn extensionless_dash_uses_browser_mime_and_proxies_expanded_segment_requests() {
    let upstream = Upstream::start(|request| {
        if request.starts_with("GET /manifest ") {
            reply(
                "application/dash+xml",
                r#"<MPD><Period><AdaptationSet><SegmentTemplate duration="1" media="seg-$Number%03d$.m4s" initialization="init.mp4"/><Representation id="video" bandwidth="100"/></AdaptationSet></Period></MPD>"#,
            )
        } else {
            reply("video/mp4", "dash-fragment")
        }
    });
    let server = MediaServer::start_local().unwrap();
    let url = upstream.url("/manifest");
    let replay = crate::credentials::bind_replay_source_url(
        &json!({"cookie":"dash=private"}).to_string(),
        &url,
    );
    server
        .mount_proxy(
            "dash",
            TaskSpec {
                url,
                mime_type: "application/dash+xml".into(),
                ..Default::default()
            },
            replay,
        )
        .unwrap();
    assert!(server
        .cast_url_for("dash", "127.0.0.1")
        .ends_with("/index.mpd"));
    let (_, mpd) = request(&server, "GET", "/media/dash/index.mpd", "");
    let doc = roxmltree::Document::parse(&mpd).unwrap();
    let template = doc
        .descendants()
        .find(|node| node.has_tag_name("SegmentTemplate"))
        .unwrap();
    let local = template
        .attribute("media")
        .unwrap()
        .replace("$Number$", "9");
    assert_eq!(
        request(&server, "GET", &local, "Range: bytes=0-12\r\n").1,
        "dash-fragment"
    );
    let logs = upstream.requests.lock().unwrap();
    assert!(logs[1].starts_with("GET /seg-009.m4s "));
    assert!(logs.iter().all(|req| req.contains("Cookie: dash=private")));
}

#[test]
fn public_cast_manifest_blocks_ssrf_subroutes_and_redirects_while_preserving_lan_mounts() {
    let secret = Upstream::start(|_| reply("text/plain", "secret-internal-metadata"));
    let secret_url = secret.url("/latest/meta-data/");

    // 1. Public cast root rejects loopback, link-local, RFC1918, non-HTTP, and host templates.
    let public_proxy = MediaProxy::new(
        TaskSpec {
            url: "https://public-cast.example/master.m3u8".into(),
            ..Default::default()
        },
        String::new(),
    )
    .unwrap();
    for forbidden in [
        secret_url.as_str(),
        "http://127.0.0.1:8080/private.ts",
        "http://localhost:8080/private.ts",
        "http://[::1]:8080/private.ts",
        "http://169.254.169.254/latest/meta-data/",
        "http://192.168.1.1/router.ts",
        "http://10.0.0.1/internal.ts",
        "http://0.0.0.0/zero.ts",
        "javascript:alert(1)",
        "file:///C:/Windows/win.ini",
    ] {
        let hls = format!("#EXTM3U\n#EXTINF:4,\n{forbidden}\n");
        assert!(
            rewrite_hls(&hls, "https://public-cast.example/master.m3u8", |url| {
                public_proxy.route_literal("/media/pub", url)
            })
            .is_err(),
            "expected public rewrite to reject {forbidden}"
        );
    }
    assert!(public_proxy
        .route_template("/media/pub", "http://127.0.0.$Number$/seg.m4s".into())
        .is_err());

    // Even if a private route ID existed in the table, `serve` itself refuses to connect.
    let injected_id = public_proxy
        .routes
        .lock()
        .unwrap()
        .register(secret_url.clone(), false);
    let probe_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let probe_addr = probe_listener.local_addr().unwrap();
    let client_thread = thread::spawn(move || {
        let mut client = TcpStream::connect(probe_addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client
            .write_all(
                format!("GET /media/pub/r/{injected_id} HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).unwrap();
        String::from_utf8(resp).unwrap()
    });
    let (accepted, _) = probe_listener.accept().unwrap();
    let req_head = {
        let mut clone = accepted.try_clone().unwrap();
        read_headers(&mut clone)
    };
    public_proxy
        .serve(
            accepted,
            &req_head,
            &format!("r/{injected_id}"),
            "/media/pub",
        )
        .unwrap();
    let raw_resp = client_thread.join().unwrap();
    assert!(raw_resp.starts_with("HTTP/1.1 403"), "{raw_resp}");
    assert!(secret.requests.lock().unwrap().is_empty());

    // 2. End-to-end through MediaServer with a public root (via local mock HTTP proxy):
    //    both inline private child URLs and 302 redirects from public child -> 127.0.0.1 fail closed.
    let secret_for_proxy = secret_url.clone();
    let forward_proxy = Upstream::start(move |req| {
        if req.contains("/inline.m3u8") {
            reply(
                "application/vnd.apple.mpegurl",
                &format!("#EXTM3U\n#EXTINF:4,\n{secret_for_proxy}\n#EXT-X-ENDLIST\n"),
            )
        } else if req.contains("/redir.m3u8") {
            reply(
                "application/vnd.apple.mpegurl",
                "#EXTM3U\n#EXTINF:4,\nhttp://203.0.113.20/seg.ts\n#EXT-X-ENDLIST\n",
            )
        } else if req.contains("/seg.ts") {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {secret_for_proxy}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        }
    });
    let server = MediaServer::start_local().unwrap();
    server
        .mount_proxy(
            "pub-inline",
            TaskSpec {
                url: "http://203.0.113.20/inline.m3u8".into(),
                proxy: format!("http://{}", forward_proxy.address),
                ..Default::default()
            },
            String::new(),
        )
        .unwrap();
    let (inline_head, _) = request(&server, "GET", "/media/pub-inline/index.m3u8", "");
    assert!(inline_head.starts_with("HTTP/1.1 502"), "{inline_head}");

    server
        .mount_proxy(
            "pub-redir",
            TaskSpec {
                url: "http://203.0.113.20/redir.m3u8".into(),
                proxy: format!("http://{}", forward_proxy.address),
                ..Default::default()
            },
            String::new(),
        )
        .unwrap();
    let (redir_manifest_head, redir_manifest) =
        request(&server, "GET", "/media/pub-redir/index.m3u8", "");
    assert!(
        redir_manifest_head.starts_with("HTTP/1.1 200"),
        "{redir_manifest_head}"
    );
    let seg_route = redir_manifest
        .lines()
        .find(|line| line.starts_with("/media/pub-redir/r/"))
        .unwrap();
    let (seg_head, seg_body) = request(&server, "GET", seg_route, "");
    assert!(seg_head.starts_with("HTTP/1.1 502"), "{seg_head}");
    assert!(seg_body.is_empty());
    assert!(secret.requests.lock().unwrap().is_empty());

    // 3. Legitimate LAN cast root allows LAN peers, while still blocking link-local & host loopback.
    let lan_proxy = MediaProxy::new(
        TaskSpec {
            url: "http://192.168.10.20:8080/live.m3u8".into(),
            ..Default::default()
        },
        String::new(),
    )
    .unwrap();
    assert!(lan_proxy
        .route_literal("/media/lan", "http://192.168.10.21:8080/seg1.ts".into())
        .is_ok());
    assert!(lan_proxy
        .route_literal(
            "/media/lan",
            "http://169.254.169.254/latest/meta-data/".into()
        )
        .is_err());
    assert!(lan_proxy
        .route_literal("/media/lan", "http://127.0.0.1:8080/local-admin".into())
        .is_err());
}
