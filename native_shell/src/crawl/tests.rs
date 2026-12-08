use super::*;

#[test]
fn css_import_with_url_text_produces_disjoint_replacements() {
    let css = r#"@import "dir/url(inner).css"; body { background: url(bg.png) }"#;
    let spans: Vec<_> = css_spans(css)
        .into_iter()
        .map(|s| &css[s.start..s.end])
        .collect();
    assert_eq!(spans, ["dir/url(inner).css", "bg.png"]);
}

#[test]
fn canonical_removes_loops_without_decoding_path_separators() {
    assert_eq!(
        canonical("http://EXAMPLE.test/a/%2e%2e/b#one"),
        canonical("http://example.test/b")
    );
    assert_ne!(
        canonical("http://example.test/a%2fb"),
        canonical("http://example.test/a/b")
    );
    assert!(canonical("http://example.test/%中文").is_some());
    assert!(canonical("javascript:alert(1)").is_none());
    assert_eq!(
        canonical("http://example.test/?q=&amp;"),
        Some("http://example.test:80/?q=&amp;".into())
    );
}

#[test]
fn static_references_respect_base_and_skip_script_comments() {
    let text = r#"<!-- <a href="/comment"> --><base href="/assets/">
        <script>const x='<a href="/script">';</script>
        <style>/*url('/comment.png')*/ @import 'theme.css'; .x{background:url("bg.png")}</style>
        <a href="../next#fragment">next</a><img srcset="one.png 1x, two.png 2x" style="background:url(three.png)">"#;
    let refs = references(text, "http://example.test/index.html", "page");
    let urls: Vec<_> = refs.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(
        refs.iter()
            .find(|r| r.url.ends_with("/next"))
            .unwrap()
            .fragment,
        "#fragment"
    );
    assert!(!urls
        .iter()
        .any(|s| s.contains("comment") || s.contains("script")));
    for path in [
        "/assets/theme.css",
        "/assets/bg.png",
        "/next",
        "/assets/one.png",
        "/assets/two.png",
        "/assets/three.png",
    ] {
        assert!(
            urls.contains(&format!("http://example.test:80{path}").as_str()),
            "{urls:?}"
        );
    }
    for r in refs {
        assert!(text.get(r.start..r.end).is_some());
    }
}

#[test]
fn sync_resource_succeeds_with_empty_temp_dir_and_nested_update_download_dir() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_thread = Arc::clone(&server_stop);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let page = b"<html><body><a href=\"/asset.bin\">asset</a></body></html>";
        let payload = b"crawl-sync-payload";
        while !server_stop_thread.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first_line = String::new();
            if reader.read_line(&mut first_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");
            if path == "/index.html" {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    page.len()
                );
                if method != "HEAD" {
                    let _ = stream.write_all(page);
                }
            } else if path == "/asset.bin" {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nETag: \"crawl-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                if method != "HEAD" {
                    let _ = stream.write_all(payload);
                }
            } else {
                let _ = write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        }
    });

    let root = std::env::temp_dir().join(format!(
        "hls-v7-crawl-workdir-{}-{}",
        std::process::id(),
        now()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let coordinator = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    coordinator
        .set_setting("legal_terms_accepted", serde_json::json!(true))
        .unwrap();
    coordinator
        .set_setting(
            "download_dir",
            serde_json::json!(root.to_string_lossy().into_owned()),
        )
        .unwrap();
    coordinator
        .set_setting("temp_dir", serde_json::json!(""))
        .unwrap();
    coordinator
        .set_setting("proxy_mode", serde_json::json!("direct"))
        .unwrap();

    let created = dispatch(
        &coordinator,
        CrawlRequest::Create {
            spec: CrawlSpec {
                entry_url: format!("http://{addr}/index.html"),
                output_dir: String::new(),
                max_depth: 1,
                max_pages: 5,
                page_concurrency: 1,
                same_origin: true,
                ..Default::default()
            },
        },
    )
    .unwrap();
    let project_id = created[0].id.clone();
    let stop = AtomicBool::new(false);

    // Tick 1: discover /index.html -> finds /asset.bin.
    tick(&coordinator, &project_id, &stop).unwrap();
    let project = dispatch(
        &coordinator,
        CrawlRequest::Enqueue {
            project_id: project_id.clone(),
            urls: Vec::new(),
        },
    )
    .unwrap()
    .pop()
    .unwrap();
    assert_eq!(project.resources.len(), 1);
    assert!(project.resources[0].selected);

    // Tick 2: HEAD /asset.bin -> marks sync.pending = true.
    tick(&coordinator, &project_id, &stop).unwrap();
    // Tick 3: sync_resource dispatches CoreCommand::CreateTask with nested .updates/<hash>
    // download_dir and cleared work_dir (must not fail work_dir boundary check).
    tick(&coordinator, &project_id, &stop).unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut saved = false;
    while std::time::Instant::now() < deadline {
        tick(&coordinator, &project_id, &stop).unwrap();
        let current = load(&coordinator, &project_id).unwrap();
        let resource = &current.project.resources[0];
        assert!(
            resource.error.is_empty(),
            "sync_resource must not fail boundary validation: {}",
            resource.error
        );
        if resource.saved {
            let target = Path::new(&current.project.spec.output_dir).join(&resource.local_name);
            assert_eq!(std::fs::read(&target).unwrap(), b"crawl-sync-payload");
            saved = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saved, "crawl resource should complete and publish cleanly");

    server_stop.store(true, Ordering::Release);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn max_pages_cap_transitions_to_ready_and_still_downloads_selected_resources() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let stop_flag = server_stop.clone();
    let server = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let head = first.starts_with("HEAD ");
                    let path = first.split_whitespace().nth(1).unwrap_or("/");
                    let (ct, body, etag) = match path {
                        "/index.html" => (
                            "text/html; charset=utf-8",
                            b"<a href=\"/p2.html\">2</a><a href=\"/p3.html\">3</a><a href=\"/file.bin\">dl</a>".as_slice(),
                            None,
                        ),
                        "/p2.html" => ("text/html; charset=utf-8", b"<p>page 2</p>".as_slice(), None),
                        "/p3.html" => ("text/html; charset=utf-8", b"<p>page 3</p>".as_slice(), None),
                        "/file.bin" => ("application/octet-stream", b"cap-ok".as_slice(), Some("\"v1\"")),
                        _ => ("text/plain", b"missing".as_slice(), None),
                    };
                    let status = if body == b"missing" {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let etag_hdr = etag.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n{etag_hdr}Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    if !head {
                        let _ = stream.write_all(body);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let root = std::env::temp_dir().join(format!("hls-v7-crawl-cap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let coordinator = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    coordinator
        .set_setting("legal_terms_accepted", serde_json::json!(true))
        .unwrap();
    coordinator
        .set_setting(
            "download_dir",
            serde_json::json!(root.to_string_lossy().into_owned()),
        )
        .unwrap();
    coordinator
        .set_setting("temp_dir", serde_json::json!(""))
        .unwrap();
    coordinator
        .set_setting("proxy_mode", serde_json::json!("direct"))
        .unwrap();
    let project = dispatch(
        &coordinator,
        CrawlRequest::Create {
            spec: CrawlSpec {
                entry_url: format!("http://{addr}/index.html"),
                output_dir: String::new(),
                max_depth: 2,
                max_pages: 2,
                page_concurrency: 1,
                same_origin: true,
                offline: false,
                extensions: vec!["bin".into()],
                queue_id: crate::DEFAULT_QUEUE_ID.into(),
                ..Default::default()
            },
        },
    )
    .unwrap()
    .pop()
    .unwrap();
    let project_id = project.id;
    let stop = AtomicBool::new(false);

    // Tick 1 visits /index.html (1 page), queues /p2.html (reaching max_pages=2), and skips /p3.html without pausing!
    tick(&coordinator, &project_id, &stop).unwrap();
    // Tick 2 visits /p2.html (visited_pages=2) and transitions cleanly to "ready" with boundary reason preserved.
    tick(&coordinator, &project_id, &stop).unwrap();
    let after_discovery = load(&coordinator, &project_id).unwrap().project;
    assert_eq!(after_discovery.visited_pages, 2);
    assert_eq!(after_discovery.status, "ready");
    assert_eq!(after_discovery.reason, "达到页面数量上限");

    // Enqueue discovered resource after hitting max_pages: must still sync & download!
    dispatch(
        &coordinator,
        CrawlRequest::Enqueue {
            project_id: project_id.clone(),
            urls: Vec::new(),
        },
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut saved = false;
    while std::time::Instant::now() < deadline {
        tick(&coordinator, &project_id, &stop).unwrap();
        let current = load(&coordinator, &project_id).unwrap();
        if current.project.resources[0].saved {
            saved = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        saved,
        "cap-completed crawl project must still download enqueued resources"
    );

    // User Pause -> Resume must also recover to "ready" without erroring on boundary reason.
    dispatch(
        &coordinator,
        CrawlRequest::Pause {
            project_id: project_id.clone(),
        },
    )
    .unwrap();
    let resumed = dispatch(
        &coordinator,
        CrawlRequest::Resume {
            project_id: project_id.clone(),
        },
    )
    .unwrap()
    .pop()
    .unwrap();
    assert_eq!(resumed.status, "ready");
    // Calling Resume again when already "ready" at boundary still informs user cleanly.
    assert!(dispatch(&coordinator, CrawlRequest::Resume { project_id }).is_err());

    server_stop.store(true, Ordering::Release);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn offline_crawl_handles_non_utf8_documents_and_unwedges_failed_sync_tasks() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&server_stop);
    let gbk_css: &'static [u8] = b"/* \xC4\xE3\xBA\xC3 GBK */ body { color: #123456; }";
    let asset_v1: &'static [u8] = b"asset-generation-1";
    let asset_v2: &'static [u8] = b"asset-generation-2-ok";
    let use_v2 = Arc::new(AtomicBool::new(false));
    let use_v2_server = Arc::clone(&use_v2);

    let server = std::thread::spawn(move || {
        let page = b"<html><head><link rel=\"stylesheet\" href=\"/gbk.css\"></head><body><a href=\"/flaky.bin\">dl</a></body></html>";
        while !stop_flag.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first_line = String::new();
            if reader.read_line(&mut first_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");
            let (ct, etag, body): (&str, &str, &[u8]) = match path {
                "/index.html" => ("text/html", "\"idx-1\"", page.as_slice()),
                "/gbk.css" => ("text/css; charset=gbk", "\"gbk-1\"", gbk_css),
                "/flaky.bin" => {
                    if use_v2_server.load(Ordering::Acquire) {
                        ("application/octet-stream", "\"flaky-2\"", asset_v2)
                    } else {
                        ("application/octet-stream", "\"flaky-1\"", asset_v1)
                    }
                }
                _ => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if method != "HEAD" {
                let _ = stream.write_all(body);
            }
        }
    });

    let root = std::env::temp_dir().join(format!(
        "hls-v7-crawl-g7-6-{}-{}",
        std::process::id(),
        now()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let coordinator = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    coordinator
        .set_setting("legal_terms_accepted", serde_json::json!(true))
        .unwrap();
    coordinator
        .set_setting(
            "download_dir",
            serde_json::json!(root.to_string_lossy().into_owned()),
        )
        .unwrap();
    coordinator
        .set_setting("temp_dir", serde_json::json!(""))
        .unwrap();
    coordinator
        .set_setting("proxy_mode", serde_json::json!("direct"))
        .unwrap();

    let project = dispatch(
        &coordinator,
        CrawlRequest::Create {
            spec: CrawlSpec {
                entry_url: format!("http://{addr}/index.html"),
                output_dir: String::new(),
                max_depth: 1,
                max_pages: 5,
                page_concurrency: 1,
                same_origin: true,
                offline: true,
                queue_id: crate::DEFAULT_QUEUE_ID.into(),
                ..Default::default()
            },
        },
    )
    .unwrap()
    .pop()
    .unwrap();
    let project_id = project.id;
    let stop = AtomicBool::new(false);

    // Discover /index.html and /gbk.css without pausing on non-UTF-8 CSS bytes.
    tick(&coordinator, &project_id, &stop).unwrap();
    tick(&coordinator, &project_id, &stop).unwrap();
    let discovered = load(&coordinator, &project_id).unwrap();
    assert_eq!(discovered.project.status, "ready");
    assert_eq!(discovered.project.resources.len(), 3);

    let index_url = discovered
        .project
        .resources
        .iter()
        .find(|r| r.url.ends_with("/index.html"))
        .unwrap()
        .url
        .clone();
    let css_url = discovered
        .project
        .resources
        .iter()
        .find(|r| r.url.ends_with("/gbk.css"))
        .unwrap()
        .url
        .clone();
    let flaky_url = discovered
        .project
        .resources
        .iter()
        .find(|r| r.url.ends_with("/flaky.bin"))
        .unwrap()
        .url
        .clone();

    // Select /index.html and /gbk.css first: non-UTF-8 CSS must sync and save verbatim without aborting!
    dispatch(
        &coordinator,
        CrawlRequest::Enqueue {
            project_id: project_id.clone(),
            urls: vec![index_url.clone(), css_url.clone()],
        },
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        tick(&coordinator, &project_id, &stop).unwrap();
        let cur = load(&coordinator, &project_id).unwrap();
        assert_ne!(
            cur.project.status, "paused",
            "reason: {}",
            cur.project.reason
        );
        let idx_res = cur
            .project
            .resources
            .iter()
            .find(|r| r.url == index_url)
            .unwrap();
        let css_res = cur
            .project
            .resources
            .iter()
            .find(|r| r.url == css_url)
            .unwrap();
        if idx_res.saved && css_res.saved && !cur.rewrite_needed {
            let css_target = Path::new(&cur.project.spec.output_dir).join(&css_res.local_name);
            assert_eq!(std::fs::read(&css_target).unwrap(), gbk_css);
            let idx_target = Path::new(&cur.project.spec.output_dir).join(&idx_res.local_name);
            let rewritten_html = std::fs::read_to_string(&idx_target).unwrap();
            assert!(rewritten_html.contains(&css_res.local_name));
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let after_css = load(&coordinator, &project_id).unwrap();
    assert!(
        after_css
            .project
            .resources
            .iter()
            .find(|r| r.url == css_url)
            .unwrap()
            .saved
    );

    // Now enqueue /flaky.bin, let generation-1 task complete on disk, then move its staged file
    // BEFORE sync_resource harvests it so line 627 validation fails.
    dispatch(
        &coordinator,
        CrawlRequest::Enqueue {
            project_id: project_id.clone(),
            urls: vec![flaky_url.clone()],
        },
    )
    .unwrap();
    // HEAD check -> pending=true, generation=1
    sync_resource(&coordinator, &project_id, &flaky_url).unwrap();
    // CreateTask for generation=1
    sync_resource(&coordinator, &project_id, &flaky_url).unwrap();
    let gen1_key = format!("{project_id}:{}:1", hash(&flaky_url));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut gen1_output = String::new();
    while std::time::Instant::now() < deadline {
        let maybe_done = {
            let core = coordinator.lock().unwrap();
            core.tasks().into_iter().find(|t| {
                t.status == "completed"
                    && core
                        .task_spec(&t.task_id)
                        .is_some_and(|s| s.crawl_resource_key == gen1_key)
            })
        };
        if let Some(done) = maybe_done {
            gen1_output = done.output_path;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(!gen1_output.is_empty(), "gen1 sync task did not complete");
    std::fs::remove_file(&gen1_output).unwrap();

    // Harvesting now fails validation and MUST clear sync.pending so future syncs aren't wedged!
    sync_resource(&coordinator, &project_id, &flaky_url).unwrap();
    let failed_state = load(&coordinator, &project_id).unwrap();
    assert!(!failed_state.sync[&flaky_url].pending);
    assert!(failed_state
        .project
        .resources
        .iter()
        .find(|r| r.url == flaky_url)
        .unwrap()
        .error
        .contains("下载成品已移动"));

    // User clicks Sync after server updates to v2: must advance to generation 2 and succeed!
    use_v2.store(true, Ordering::Release);
    dispatch(
        &coordinator,
        CrawlRequest::Sync {
            project_id: project_id.clone(),
        },
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut recovered = false;
    while std::time::Instant::now() < deadline {
        tick(&coordinator, &project_id, &stop).unwrap();
        let cur = load(&coordinator, &project_id).unwrap();
        let res = cur
            .project
            .resources
            .iter()
            .find(|r| r.url == flaky_url)
            .unwrap();
        if res.saved && res.etag == "\"flaky-2\"" {
            assert_eq!(cur.sync[&flaky_url].generation, 2);
            let target = Path::new(&cur.project.spec.output_dir).join(&res.local_name);
            assert_eq!(std::fs::read(&target).unwrap(), asset_v2);
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(recovered, "failed sync task stayed wedged after user Sync");

    server_stop.store(true, Ordering::Release);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn crawl_seen_set_is_bounded_by_max_pages_and_max_seen_under_sqlite_limit() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&server_stop);

    let mut index_html = String::from("<html><body>");
    for i in 0..1500 {
        index_html.push_str(&format!(
            "<a href=\"/p{i}.html?pad={}\">{i}</a>",
            "x".repeat(120)
        ));
    }
    index_html.push_str("</body></html>");
    let index_bytes = index_html.into_bytes();

    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first_line = String::new();
                    if reader.read_line(&mut first_line).unwrap_or(0) == 0 {
                        continue;
                    }
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let body: &[u8] = if path == "/index.html" {
                        &index_bytes
                    } else {
                        b"<html><body>leaf</body></html>"
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(body);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let root = std::env::temp_dir().join(format!(
        "hls-v7-crawl-seen-cap-{}-{}",
        std::process::id(),
        now()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let coordinator = CoreCoordinator::new(crate::PersistentCore::in_memory().unwrap());
    coordinator
        .set_setting("legal_terms_accepted", serde_json::json!(true))
        .unwrap();
    coordinator
        .set_setting(
            "download_dir",
            serde_json::json!(root.to_string_lossy().into_owned()),
        )
        .unwrap();
    coordinator
        .set_setting("temp_dir", serde_json::json!(""))
        .unwrap();
    coordinator
        .set_setting("proxy_mode", serde_json::json!("direct"))
        .unwrap();

    let project = dispatch(
        &coordinator,
        CrawlRequest::Create {
            spec: CrawlSpec {
                entry_url: format!("http://{addr}/index.html"),
                output_dir: String::new(),
                max_depth: 2,
                max_pages: 2,
                page_concurrency: 1,
                same_origin: true,
                offline: false,
                queue_id: crate::DEFAULT_QUEUE_ID.into(),
                ..Default::default()
            },
        },
    )
    .unwrap()
    .pop()
    .unwrap();
    let project_id = project.id;
    let stop = AtomicBool::new(false);

    tick(&coordinator, &project_id, &stop).unwrap();
    tick(&coordinator, &project_id, &stop).unwrap();
    let state = load(&coordinator, &project_id).unwrap();
    assert_eq!(state.project.status, "ready");
    assert_eq!(state.project.visited_pages, 2);
    assert_eq!(state.project.reason, "达到页面数量上限");
    assert_eq!(
        state.seen.len(),
        2,
        "unvisited links past max_pages must not bloat state.seen"
    );
    assert!(state.seen.len() <= MAX_SEEN);
    let serialized = serde_json::to_string(&state).unwrap();
    assert!(serialized.len() < 3 * 1024 * 1024);

    server_stop.store(true, Ordering::Release);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&root);
}
