use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};

#[test]
fn local_proxy_receives_vaulted_http_basic_credentials() {
    let (endpoint, proxy_thread) = serve_redirect_test_responses(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into(),
    ]);
    let mut store = crate::CoreStore::in_memory().unwrap();
    let raw = endpoint.replacen("://", "://alice:secret@", 1);
    store.set_setting("proxy_url", &raw).unwrap();
    let clean = store.setting_string("proxy_url", "").unwrap();
    let proxy = store.hydrate_proxy(&clean).unwrap();
    let (status, body) =
        fetch_bytes_limited("http://127.0.0.1:1/file", &HashMap::new(), &proxy, 16).unwrap();
    assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    let request = proxy_thread.join().unwrap().remove(0);
    assert!(request
        .lines()
        .any(|line| line.eq_ignore_ascii_case("Proxy-Authorization: Basic YWxpY2U6c2VjcmV0")));
}

fn post_test_job(url: String, body_path: PathBuf) -> Job {
    Job {
        url,
        headers: HashMap::from([(
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        )]),
        output: PathBuf::new(),
        connections: 1,
        chunk_bytes: 1,
        total: 0,
        sequential: true,
        resume_from: 0,
        proxy: crate::net_policy::DIRECT_PROXY_SENTINEL.into(),
        resource_key: String::new(),
        etag: String::new(),
        last_modified: String::new(),
        control: PathBuf::new(),
        progress: PathBuf::new(),
        method: "POST".into(),
        body_path,
        mirrors: Vec::new(),
        replay_json: String::new(),
        curl_body_limit: None,
        range_stop: None,
        installer_download: false,
        origin_boundary: String::new(),
    }
}

#[test]
fn installer_transfer_rejects_untrusted_destination_before_opening_connection() {
    let mut job = post_test_job(
        "https://github.com/ciaooo55/hls-downloader/asset".into(),
        PathBuf::new(),
    );
    job.installer_download = true;
    for next in [
        "http://github.com/ciaooo55/hls-downloader/asset",
        "https://cdn.invalid/asset",
    ] {
        let result = fetch_follow_restricted(&job, None, None, Some(next));
        assert!(
            matches!(result, Err(EngineError::Failed(error)) if error.contains("Installer redirect"))
        );
    }
}

#[test]
fn public_entry_rejects_private_redirect_targets_before_connecting() {
    let job = post_test_job("https://203.0.113.20/entry".into(), PathBuf::new());
    let base = parse_http_url(&job.url).unwrap();
    for host in [
        "127.0.0.1",
        "127.9.8.7",
        "169.254.169.254",
        "[::1]",
        "10.0.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "localhost.",
        "[fe80::1]",
        "[fd01::1]",
        "0.0.0.0",
        "[::]",
        "[::ffff:10.0.0.1]",
        "127.1",
        "0x7f000001",
    ] {
        let next = resolve_location(&base, &format!("https://{host}/child"));
        assert!(
            matches!(fetch_follow_restricted(&job, None, None, Some(&next)),
            Err(EngineError::Failed(message)) if message.contains("private network")),
            "{host}"
        );
    }
}

#[cfg(windows)]
#[test]
fn public_proxy_response_cannot_redirect_to_loopback() {
    let entry = "http://203.0.113.20/entry";
    for via_curl in [false, true] {
        if via_curl && curl_exe_for(entry).is_none() {
            continue;
        }
        let (proxy, server) = serve_redirect_test_responses(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/private\r\nContent-Length: 0\r\n\r\n"
                .into(),
        ]);
        let mut job = post_test_job(entry.into(), PathBuf::new());
        job.method = "GET".into();
        job.proxy = proxy;
        let result = if via_curl {
            fetch_curl_follow(&job, None).unwrap()
        } else {
            fetch_follow(&job, None)
        };
        assert!(
            matches!(result, Err(EngineError::Failed(error)) if error.contains("private network"))
        );
        assert!(server.join().unwrap()[0].contains("/entry"));
    }
}

#[test]
fn curl_request_args_preserve_post_body_without_inventing_content_type() {
    let mut job = post_test_job(
        "https://example.test/upload".into(),
        PathBuf::from("body.bin"),
    );
    let args = curl_request_args(&job, &job.headers);
    assert_eq!(
        args,
        vec![
            OsString::from("--request"),
            OsString::from("POST"),
            OsString::from("--data-binary"),
            OsString::from("@body.bin"),
        ]
    );
    job.headers.clear();
    let args = curl_request_args(&job, &job.headers);
    assert_eq!(args[4], OsString::from("-H"));
    assert_eq!(args[5], OsString::from("Content-Type:"));
    job.body_path.clear();
    let args = curl_request_args(&job, &job.headers);
    assert_eq!(args[3], OsString::new());
}

#[cfg(windows)]
#[test]
fn winhttp_posts_the_job_body_bytes() {
    use std::net::TcpListener;
    use std::sync::mpsc;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, received) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            request.push(byte[0]);
        }
        let split = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8_lossy(&request[..split]).to_string();
        let length = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = request[split + 4..].to_vec();
        while body.len() < length {
            let mut buf = vec![0u8; length - body.len()];
            let got = stream.read(&mut buf).unwrap();
            if got == 0 {
                break;
            }
            body.extend_from_slice(&buf[..got]);
        }
        sent.send((head, body)).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("hls-winhttp-post-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let body_path = dir.join("request.bin");
    fs::write(&body_path, b"alpha=1&beta=two").unwrap();
    let job = post_test_job(format!("http://{address}/upload"), body_path);
    let fetched = winhttp::get(&job, &job.url, None, &[]).unwrap();
    assert_eq!(fetched.status, 200);
    drop(fetched);
    let (head, body) = received.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(head.starts_with("POST /upload HTTP/1.1"));
    assert_eq!(body, b"alpha=1&beta=two");
    server.join().unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn origin_connect_pool_does_not_share_live_handles() {
    let mut pool = IdleHandlePool::default();
    assert_eq!(origin_connect_key("p", "cdn.test", 443), "p|cdn.test|443");
    assert!(pool.take("a").is_none());
    assert!(pool.put("a".into(), 11));
    assert!(pool.put("a".into(), 12));
    assert_eq!(pool.take("a"), Some(12));
    assert_eq!(pool.take("a"), Some(11));
    assert!(pool.take("a").is_none());
    assert!(
        pool.idle.is_empty(),
        "checked-out origins must not accumulate"
    );
    assert!(!pool.put("a".into(), 0));
    for index in 1..=CONNECT_POOL_PER_KEY {
        assert!(pool.put("full".into(), index));
    }
    assert!(!pool.put("full".into(), 99));
    for index in 0..1024 {
        let key = format!("origin-{index}");
        assert!(pool.put(key.clone(), 100));
        assert_eq!(pool.take(&key), Some(100));
    }
    assert_eq!(pool.idle.len(), 1, "only the full idle bucket remains");
}

#[test]
fn hls_byte_range_fetch_validates_and_returns_only_the_requested_bytes() {
    let body = b"0123456789";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_capped_ranges(body, 64, Arc::clone(&seen));
    let bytes = fetch_hls_bytes_range(&url, &HashMap::new(), "", 3, 4).unwrap();
    assert_eq!(bytes, b"3456");
    assert!(seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains(&3));
}

#[test]
fn ranged_file_download_rejects_whole_files_wrong_bounds_and_incomplete_bodies() {
    for (case, response, untouched) in [
        ("ignored", "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nABCD", true),
        ("missing-range", "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\n\r\nABCD", true),
        ("wrong-range", "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-4/10\r\nContent-Length: 4\r\n\r\nABCD", true),
        ("wrong-length", "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/10\r\nContent-Length: 5\r\n\r\nABCDE", true),
        ("changed-etag", "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/10\r\nETag: \"other\"\r\nContent-Length: 4\r\n\r\nABCD", true),
        ("encoded", "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/10\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\n\r\nABCD", true),
        ("truncated", "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/10\r\nContent-Length: 4\r\n\r\nABC", false),
        ("oversized", "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/10\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nABCDE\r\n0\r\n\r\n", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/media", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" { break; }
            }
            socket.write_all(response.as_bytes()).unwrap();
        });
        let (job, dir) = temp_job(&url, false, 1, 4);
        fs::write(&job.output, b"keep").unwrap();
        let result = download_bytes_range(&job, 2, 4);
        server.join().unwrap();
        assert!(result.is_err(), "{case}: {result:?}");
        let bytes = fs::read(&job.output).unwrap();
        if untouched { assert_eq!(bytes, b"keep", "{case}"); }
        else { assert!(bytes.len() <= 4, "{case}"); }
        fs::remove_dir_all(dir).unwrap();
    }
    let (job, dir) = temp_job("http://127.0.0.1:1/", false, 1, 4);
    fs::write(&job.output, b"keep").unwrap();
    fs::write(&job.control, "pause").unwrap();
    assert!(matches!(
        download_bytes_range(&job, 0, 4),
        Err(EngineError::Pause)
    ));
    assert!(matches!(
        download_bytes_range(&job, 0, 0),
        Err(EngineError::RangeUnsupported(_))
    ));
    assert!(matches!(
        download_bytes_range(&job, u64::MAX, 2),
        Err(EngineError::RangeUnsupported(_))
    ));
    assert_eq!(fs::read(&job.output).unwrap(), b"keep");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn hls_byte_range_rejects_oversize_body_before_eof() {
    for (use_proxy, declared_length) in [(false, false), (false, true), (true, false), (true, true)]
    {
        if use_proxy && !cfg!(windows) {
            continue;
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let proxy = if use_proxy {
            url.clone()
        } else {
            String::new()
        };
        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let framing = if declared_length {
                "Content-Length: 64\r\n"
            } else {
                "Transfer-Encoding: chunked\r\n"
            };
            let _ = write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-7/8\r\n{framing}Connection: close\r\n\r\n");
            let _ = stream.write_all(if declared_length {
                b"123456789"
            } else {
                b"9\r\n123456789\r\n"
            });
            sent_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            if !declared_length {
                let _ = stream.write_all(b"0\r\n\r\n");
            }
        });
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let client = thread::spawn(move || {
            let result = fetch_hls_bytes_range(&url, &HashMap::new(), &proxy, 0, 8);
            done_tx.send(result).unwrap();
        });
        sent_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = done_rx.recv_timeout(Duration::from_secs(3));
        release_tx.send(()).unwrap();
        server.join().unwrap();
        client.join().unwrap();
        let error = result
            .expect("oversized body must be rejected before server EOF")
            .unwrap_err();
        assert!(error.to_string().contains("byte range"), "{error}");
    }
}

#[test]
fn active_split_defaults_on_only_for_validated_resources() {
    let (mut job, dir) = temp_job("http://127.0.0.1/", false, 1, 2);
    for (etag, modified, enabled) in [
        ("\"v1\"", "", true),
        (" W/\"v1\" ", "", false),
        ("w/\"v1\"", "", false),
        ("", "", false),
        ("", "Wed, 21 Oct 2015 07:28:00 GMT", true),
        ("W/\"v1\"", "Wed, 21 Oct 2015 07:28:00 GMT", true),
        ("\"v1\"\r\nInjected: yes", "", false),
        ("", "bad\nvalue", false),
    ] {
        job.etag = etag.into();
        job.last_modified = modified.into();
        for (setting, allowed) in [
            (None, true),
            (Some("1"), true),
            (Some("other"), true),
            (Some(""), true),
            (Some("0"), false),
            (Some("false"), false),
            (Some("off"), false),
        ] {
            assert_eq!(
                active_split_minimum(&job, setting),
                (enabled && allowed).then_some(256 * 1024),
                "etag={etag:?}, modified={modified:?}, setting={setting:?}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn active_split_selects_largest_safe_tail_after_pending_and_connection_gates() {
    let mut scheduler = RangeScheduler::new(
        vec![
            WorkRange {
                start: 0,
                end: 1999,
            },
            WorkRange {
                start: 2000,
                end: 2999,
            },
        ],
        3,
    );
    scheduler.split_minimum = Some(100);
    let first = scheduler.claim(0).unwrap();
    {
        let mut p = first.progress.lock().unwrap();
        p.split_sample = Some((Instant::now() - Duration::from_secs(2), 0));
        p.cursor = 100;
        p.reserved_until = 1700;
    }
    // 尽管原范围可以拆分，先领取待办；尚未获得连接资格的 worker 不能拆分。
    let second = scheduler.claim(1).unwrap();
    {
        let mut p = second.progress.lock().unwrap();
        assert_eq!((p.cursor, p.stop), (2000, 2999));
        p.split_sample = Some((Instant::now() - Duration::from_secs(2), 2000));
        p.cursor = 2100;
        p.reserved_until = 2200;
    }
    assert!(scheduler.claim(2).is_none());
    scheduler.note_success();
    scheduler.note_success();
    let tail = scheduler.claim(2).unwrap();
    let p = tail.progress.lock().unwrap();
    assert_eq!((p.cursor, p.stop), (2600, 2999));
    assert_eq!(second.progress.lock().unwrap().stop, 2599);
    assert_eq!(first.progress.lock().unwrap().stop, 1999);
}

#[test]
fn active_split_preserves_reserved_read_and_never_overlaps_tail() {
    let mut scheduler = RangeScheduler::new(vec![WorkRange { start: 0, end: 999 }], 2);
    scheduler.split_minimum = Some(100);
    let original = scheduler.claim(0).unwrap();
    assert!(
        scheduler.claim(1).is_none(),
        "a response is not splittable before identity and transport validation"
    );
    {
        let mut progress = original.progress.lock().unwrap();
        progress.start_split_sample();
        progress.cursor = 100;
        progress.reserved_until = 400;
    }
    assert!(scheduler.claim(1).is_none(), "leave a fresh response alone");
    original.progress.lock().unwrap().split_sample =
        Some((Instant::now() - Duration::from_secs(2), 0));
    let tail = scheduler.claim(1).unwrap();
    let first = original.progress.lock().unwrap();
    let second = tail.progress.lock().unwrap();
    assert_eq!((first.cursor, first.stop), (100, 699));
    assert_eq!((second.cursor, second.stop), (700, 999));
    assert!(first.stop >= first.reserved_until);
    assert_eq!(first.stop + 1, second.cursor);
    assert_eq!(
        second.stop - first.cursor + 1,
        (first.stop - first.cursor + 1) + (second.stop - second.cursor + 1)
    );
    drop(second);
    drop(first);
    scheduler.complete(tail.id);
    assert!(
        scheduler.claim(1).is_none(),
        "do not split the same response twice in a burst"
    );
    {
        let mut p = original.progress.lock().unwrap();
        // 已结束的读操作可能仍保留较大的预留区；下一次 fetch 必须原子重置。
        assert_eq!(p.begin_fetch(), (100, 699));
        assert_eq!(p.reserved_until, p.cursor);
        assert!(p.split_sample.is_none());
    }
    assert!(
        scheduler.claim(1).is_none(),
        "fetch/validation must not be split"
    );
    {
        let mut p = original.progress.lock().unwrap();
        // 新流式响应校验成功后重新开放，并重新预留正在读/写的区间。
        p.split_sample = Some((Instant::now() - Duration::from_secs(2), 100));
        p.reserved_until = 400;
    }
    let tail = scheduler.claim(1).unwrap();
    let p = tail.progress.lock().unwrap();
    assert_eq!((p.cursor, p.stop), (550, 699));
    drop(p);
    let p = original.progress.lock().unwrap();
    assert_eq!(p.stop, 549);
    assert!(p.stop >= p.reserved_until);
    drop(p);
    scheduler.complete(tail.id);
    original.progress.lock().unwrap().split_sample =
        Some((Instant::now() - Duration::from_secs(2), 100));
    assert!(
        scheduler.claim(1).is_none(),
        "both halves must meet the minimum"
    );
}

#[test]
fn active_split_leaves_a_nearly_finished_transfer_alone_but_helps_if_it_stalls() {
    let mut scheduler = RangeScheduler::new(
        vec![WorkRange {
            start: 0,
            end: 2999,
        }],
        2,
    );
    scheduler.split_minimum = Some(100);
    let active = scheduler.claim(0).unwrap();
    {
        let mut p = active.progress.lock().unwrap();
        p.split_sample = Some((Instant::now() - Duration::from_secs(2), 0));
        p.cursor = 2000;
        p.reserved_until = 2200;
    }
    assert!(scheduler.claim(1).is_none());
    // 原连接长时间没有新进度，保持相同偏移也应能重新获得协助。
    active.progress.lock().unwrap().split_sample =
        Some((Instant::now() - Duration::from_secs(8), 0));
    let helper = scheduler.claim(1).unwrap();
    assert_eq!(helper.progress.lock().unwrap().cursor, 2600);
}

#[test]
fn durable_checkpoints_are_paced_but_bounded() {
    let mib = 1024 * 1024;
    let never = || panic!("playback must not be probed below the byte threshold");
    assert!(!durable_checkpoint_due(
        DURABLE_CHECKPOINT_BYTES - 1,
        Duration::from_secs(60),
        never
    ));
    // 字节门槛已到但距上次提交太近：不提交，除非处于边播边下。
    assert!(!durable_checkpoint_due(
        8 * mib,
        Duration::from_millis(100),
        || false
    ));
    assert!(durable_checkpoint_due(
        8 * mib,
        Duration::from_millis(100),
        || true
    ));
    assert!(durable_checkpoint_due(
        8 * mib,
        DURABLE_CHECKPOINT_INTERVAL,
        || false
    ));
    // 未同步量的硬上限不受时间门槛影响。
    assert!(durable_checkpoint_due(
        DURABLE_CHECKPOINT_MAX_BYTES,
        Duration::ZERO,
        || false
    ));
    let checkpoints = RangeCheckpoints::new(Vec::new());
    thread::sleep(Duration::from_millis(5));
    assert!(checkpoints.since_last_commit() >= Duration::from_millis(5));
    checkpoints.mark_committed();
    assert!(checkpoints.since_last_commit() < Duration::from_millis(5));
}

#[test]
fn range_retry_delay_keeps_exponential_floor_and_bounded_jitter() {
    for (attempt, base) in [(1u32, 200u64), (2, 400), (3, 800), (4, 1600), (9, 1600)] {
        assert_eq!(range_retry_delay_ms(attempt, 0), base);
        assert_eq!(range_retry_delay_ms(attempt, base / 2), base + base / 2);
        for seed in [1u64, 77, u64::MAX, retry_jitter_seed()] {
            let delay = range_retry_delay_ms(attempt, seed);
            assert!(
                (base..=base + base / 2).contains(&delay),
                "{attempt} {delay}"
            );
        }
    }
    let seeds: std::collections::HashSet<u64> = (0..8).map(|_| retry_jitter_seed()).collect();
    assert!(seeds.len() > 1, "jitter seed must vary between calls");
}

#[test]
fn adaptive_connections_ramp_gradually_and_back_off_immediately() {
    let controller = AdaptiveConnectionController::new(12);
    assert_eq!(controller.desired(), 2);

    // Healthy transfers ramp +2 every 2 successes and reach 12 in 10 completed ranges.
    for expected in [4, 6, 8, 10, 12] {
        assert!(!controller.note_success());
        assert!(controller.note_success());
        assert_eq!(controller.desired(), expected);
    }
    assert!(!controller.note_success());
    assert_eq!(controller.desired(), 12);

    // Congestion halves immediately (div_ceil(2).max(1)) and resets success count.
    controller.note_congestion();
    assert_eq!(controller.desired(), 6);
    controller.note_congestion();
    assert_eq!(controller.desired(), 3);
    controller.note_congestion();
    assert_eq!(controller.desired(), 2);
    controller.note_success();
    assert_eq!(controller.desired(), 2);
    controller.note_success();
    assert_eq!(controller.desired(), 4);
}

#[test]
fn adaptive_scheduler_parks_excess_workers_without_duplicate_ranges() {
    let scheduler = RangeScheduler::new(
        vec![
            WorkRange { start: 0, end: 9 },
            WorkRange { start: 10, end: 19 },
            WorkRange { start: 20, end: 29 },
            WorkRange { start: 30, end: 39 },
        ],
        4,
    );
    let first = scheduler.claim(0).expect("first worker should run");
    let second = scheduler.claim(1).expect("second worker should run");
    assert!(scheduler.claim(2).is_none());

    let first_range = {
        let state = first.progress.lock().unwrap_or_else(|err| err.into_inner());
        (state.cursor, state.stop)
    };
    let second_range = {
        let state = second
            .progress
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        (state.cursor, state.stop)
    };
    assert_ne!(first_range, second_range);

    scheduler.complete(first.id);
    scheduler.note_success();
    scheduler.complete(second.id);
    scheduler.note_success();
    assert_eq!(scheduler.connections.desired(), 4);

    let third = scheduler
        .claim(2)
        .expect("third worker should run after successful ramp");
    let third_range = {
        let state = third.progress.lock().unwrap_or_else(|err| err.into_inner());
        (state.cursor, state.stop)
    };
    assert_ne!(third_range, first_range);
    assert_ne!(third_range, second_range);
    scheduler.complete(third.id);
}

#[test]
fn playback_seek_splits_pending_range_without_losing_or_overlapping_bytes() {
    let scheduler = RangeScheduler::new(
        vec![
            WorkRange { start: 0, end: 99 },
            WorkRange {
                start: 200,
                end: 299,
            },
            WorkRange {
                start: 100,
                end: 199,
            },
        ],
        2,
    );
    scheduler.playback_priority.store(25, Ordering::Relaxed);
    let target = scheduler.claim(0).unwrap();
    let target_range = {
        let state = target.progress.lock().unwrap();
        (state.cursor, state.stop)
    };
    assert_eq!(target_range, (25, 99));
    scheduler.complete(target.id);

    // 再次跳转后，两个前缀都必须回到普通调度；相同长度按起点先后领取。
    scheduler.playback_priority.store(125, Ordering::Relaxed);
    let mut ranges = vec![target_range];
    for expected in [(125, 199), (200, 299), (0, 24), (100, 124)] {
        let next = scheduler.claim(1).unwrap();
        let state = next.progress.lock().unwrap();
        let actual = (state.cursor, state.stop);
        assert_eq!(actual, expected);
        ranges.push(actual);
        drop(state);
        scheduler.complete(next.id);
    }
    ranges.sort_unstable();
    assert_eq!(ranges.first().unwrap().0, 0);
    assert_eq!(ranges.last().unwrap().1, 299);
    assert!(ranges.windows(2).all(|pair| pair[0].1 + 1 == pair[1].0));
    assert!(scheduler.claim(0).is_none());
}

#[test]
fn adaptive_connections_respect_single_connection_limit() {
    let controller = AdaptiveConnectionController::new(1);
    assert_eq!(controller.desired(), 1);
    for _ in 0..8 {
        controller.note_success();
        controller.note_congestion();
    }
    assert_eq!(controller.desired(), 1);
}

#[test]
fn slow_payload_writes_back_off_without_affecting_fast_writes() {
    let scheduler = RangeScheduler::new(Vec::new(), 8);
    scheduler.connections.desired.store(8, Ordering::Release);
    scheduler.note_storage_latency(Duration::from_millis(10));
    assert_eq!(scheduler.connections.desired(), 8);
    for expected in [4, 2, 1] {
        scheduler.note_storage_latency(Duration::from_millis(300));
        assert_eq!(scheduler.connections.desired(), expected);
    }
    scheduler.note_congestion();
    assert_eq!(scheduler.connections.desired(), 1);
    scheduler.note_storage_latency(Duration::from_secs(1));
    assert_eq!(scheduler.connections.desired(), 1);
    let single = RangeScheduler::new(Vec::new(), 1);
    single.note_storage_latency(Duration::from_secs(1));
    assert_eq!(single.connections.desired(), 1);
}

static NEXT_TEMP_JOB_ID: AtomicUsize = AtomicUsize::new(0);

fn serve_body(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = Some(value.trim().to_string());
                }
            }
            let mut stream = reader.into_inner();
            if let Some(value) = range {
                let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                let (start_text, end_text) = spec.split_once('-').unwrap();
                let start: usize = start_text.parse().unwrap();
                let end: usize = if end_text.is_empty() {
                    body.len() - 1
                } else {
                    end_text.parse().unwrap()
                };
                let actual_end = end.min(body.len() - 1);
                let slice = &body[start..=actual_end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{actual_end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn temp_job(url: &str, sequential: bool, total: u64, connections: usize) -> (Job, PathBuf) {
    let id = NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hls-http-engine-{}-{}", std::process::id(), id));
    fs::create_dir_all(&dir).unwrap();
    let output = dir.join("payload.downloading");
    let control = dir.join("control");
    let progress = dir.join("progress.json");
    fs::write(&control, "run").unwrap();
    (
        Job {
            url: url.to_string(),
            headers: HashMap::new(),
            output,
            connections,
            chunk_bytes: 16,
            total,
            sequential,
            resume_from: 0,
            proxy: String::new(),
            resource_key: url.to_string(),
            etag: "\"native-test\"".to_string(),
            last_modified: String::new(),
            control,
            progress,
            method: String::new(),
            body_path: PathBuf::new(),
            mirrors: Vec::new(),
            replay_json: String::new(),
            curl_body_limit: None,
            range_stop: None,
            installer_download: false,
            origin_boundary: String::new(),
        },
        dir,
    )
}

#[test]
fn idle_range_worker_does_not_require_payload() {
    let (job, dir) = temp_job("http://127.0.0.1:1", false, 4, 4);
    let failed = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let result = range_worker(
        2,
        &job,
        Arc::new(RangeScheduler::new(Vec::new(), 4)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(RangeCheckpoints::new(Vec::new())),
        Arc::clone(&failed),
        Arc::clone(&stop),
        true,
    );
    let error = failed.lock().unwrap().take();
    fs::remove_dir_all(dir).unwrap();
    assert!(result.is_none());
    assert!(error.is_none(), "{error:?}");
    assert!(!stop.load(Ordering::SeqCst));
}

#[test]
fn range_worker_honors_control_before_opening_payload() {
    for command in ["pause", "cancel"] {
        let (job, dir) = temp_job("http://127.0.0.1:1", false, 4, 1);
        fs::write(&job.control, command).unwrap();
        let scheduler = Arc::new(RangeScheduler::new(vec![WorkRange { start: 0, end: 3 }], 1));
        let failed = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let result = range_worker(
            0,
            &job,
            Arc::clone(&scheduler),
            Arc::new(AtomicU64::new(0)),
            Arc::new(RangeCheckpoints::new(Vec::new())),
            Arc::clone(&failed),
            Arc::clone(&stop),
            true,
        );
        let error = failed.lock().unwrap().take();
        fs::remove_dir_all(dir).unwrap();
        assert!(result.is_none());
        assert!(
            matches!(
                (&error, command),
                (Some(EngineErrorCode::Pause), "pause") | (Some(EngineErrorCode::Cancel), "cancel")
            ),
            "{error:?}"
        );
        assert!(stop.load(Ordering::SeqCst));
        assert_eq!(scheduler.pending.lock().unwrap().len(), 1);
        assert!(scheduler.active.lock().unwrap().is_empty());
    }
}

#[test]
fn range_worker_open_failure_releases_claim() {
    let (job, dir) = temp_job("http://127.0.0.1:1", false, 4, 1);
    let scheduler = Arc::new(RangeScheduler::new(vec![WorkRange { start: 0, end: 3 }], 1));
    let failed = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let result = range_worker(
        0,
        &job,
        Arc::clone(&scheduler),
        Arc::new(AtomicU64::new(0)),
        Arc::new(RangeCheckpoints::new(Vec::new())),
        Arc::clone(&failed),
        Arc::clone(&stop),
        true,
    );
    let error = failed.lock().unwrap().take();
    fs::remove_dir_all(dir).unwrap();
    assert!(result.is_none());
    assert!(matches!(error, Some(EngineErrorCode::Failed(_))));
    assert!(stop.load(Ordering::SeqCst));
    assert!(
        scheduler.is_idle(),
        "failed worker retained its range claim"
    );
}

#[test]
fn range_worker_stops_an_active_response_without_losing_the_terminal_reason() {
    for command in ["run", "pause", "cancel"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (job, dir) = temp_job(&url, false, 65536, 1);
        fs::write(&job.output, []).unwrap();
        let scheduler = Arc::new(RangeScheduler::new(
            vec![WorkRange {
                start: 0,
                end: 65535,
            }],
            1,
        ));
        let downloaded = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server_failed = Arc::clone(&failed);
        let control = job.control.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            // The request is already active; stop before making its body available.
            if command == "run" {
                *server_failed.lock().unwrap() =
                    Some(EngineErrorCode::Failed("peer HTTP 403".into()));
            } else {
                fs::write(control, command).unwrap();
            }
            server_stop.store(true, Ordering::SeqCst);
            let mut stream = reader.into_inner();
            let _ = stream.write_all(b"HTTP/1.1 206 Partial Content\r\nETag: \"native-test\"\r\nContent-Range: bytes 0-65535/65536\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(&vec![7u8; 65536]);
        });
        let response = range_worker(
            0,
            &job,
            Arc::clone(&scheduler),
            Arc::clone(&downloaded),
            Arc::new(RangeCheckpoints::new(Vec::new())),
            Arc::clone(&failed),
            Arc::clone(&stop),
            true,
        );
        server.join().unwrap();
        let error = failed.lock().unwrap().take();
        let output = fs::read(&job.output).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(response.is_none());
        assert!(scheduler.is_idle());
        assert_eq!(
            downloaded.load(Ordering::SeqCst),
            0,
            "{command}: stopped response was consumed"
        );
        assert!(output.is_empty(), "{command}: stopped response was written");
        assert!(
            match (&error, command) {
                (Some(EngineErrorCode::Failed(message)), "run") => message == "peer HTTP 403",
                (Some(EngineErrorCode::Pause), "pause")
                | (Some(EngineErrorCode::Cancel), "cancel") => true,
                _ => false,
            },
            "{command}: {error:?}"
        );
    }
}

#[test]
fn metadata_fetch_preserves_http_errors_without_consuming_error_bodies() {
    for response in [
        "HTTP/1.1 404 Not Found\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n<html>missing key</html>",
        "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n<html>missing key</html>",
        "HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n17\r\n<html>missing key</html>\r\n0\r\n\r\n",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/key", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = reader.get_mut().write_all(response.as_bytes());
        });
        let result = fetch_hls_bytes_limited(&url, &HashMap::new(), "", 16).unwrap();
        server.join().unwrap();
        assert_eq!(result.0, 404);
        assert!(result.1.is_empty());
    }
}

#[test]
fn adversarial_metadata_fetch_stops_at_the_byte_limit() {
    for (response, expected) in [
        ("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nabcde", None),
        ("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcde", None),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nabcde\r\n0\r\n\r\n", None),
        ("HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd", Some("abcd")),
        ("HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabc", None),
        ("HTTP/1.1 304 Not Modified\r\nContent-Length: 9999\r\nConnection: close\r\n\r\n", Some("")),
        ("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/10\r\nContent-Length: 4\r\n\r\nabcd", None),
        ("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\n\r\nabcd", Some("abcd")),
        ("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\n\r\nabcd", None),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = reader.get_mut().write_all(response.as_bytes());
        });
        let result = fetch_bytes_limited(&url, &HashMap::new(), "", 4);
        server.join().unwrap();
        match expected {
            Some(body) => assert_eq!(result.unwrap().1, body.as_bytes()),
            None => assert!(result.is_err(), "{response}"),
        }
    }
}

#[test]
fn metadata_body_limits_preserve_head_and_not_modified_responses() {
    for (method, response, expected_body, expected_error) in [
        (
            "HEAD",
            "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n",
            "",
            "",
        ),
        (
            "GET",
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 4096\r\n\r\n",
            "",
            "",
        ),
        (
            "GET",
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc",
            "abc",
            "",
        ),
        (
            "GET",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabcde",
            "",
            "元数据超过读取上限",
        ),
        (
            "GET",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabc",
            "",
            "元数据响应不完整",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
        });
        let (_, dir) = temp_job(&url, true, 0, 1);
        let spec = crate::TaskSpec {
            url,
            request_method: method.into(),
            work_dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let result = read_metadata(&spec, None, 4, None);
        server.join().unwrap();
        if expected_error.is_empty() {
            assert_eq!(result.unwrap().body, expected_body.as_bytes());
        } else {
            assert!(result.err().unwrap().contains(expected_error));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn range_workers_write_one_file_by_seek() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 3);
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn finishing_open_flv_saves_whole_tags_and_leaves_bounded_files_intact() {
    let prefix: Vec<u8> = [
        b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".as_slice(),
        &[9, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0x17, 1, 0, 0, 0, 13],
    ]
    .concat();
    let tail = [9u8, 0, 1, 0, 0];
    for bounded in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (job, dir) = temp_job(
            &format!("http://{}/channel", listener.local_addr().unwrap()),
            true,
            0,
            1,
        );
        let body = [prefix.clone(), tail.to_vec()].concat();
        let expected = if bounded {
            body.clone()
        } else {
            prefix.clone()
        };
        let control = job.control.clone();
        let progress = job.progress.clone();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            while !line.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            }
            let length = if bounded {
                format!("Content-Length: {}\r\n", body.len())
            } else {
                String::new()
            };
            write!(
                socket,
                "HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n"
            )
            .unwrap();
            socket.write_all(&body).unwrap();
            if !bounded {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !fs::read_to_string(&progress)
                    .unwrap_or_default()
                    .contains("recording")
                {
                    assert!(Instant::now() < deadline, "FLV was not recognized");
                    thread::sleep(Duration::from_millis(10));
                }
                crate::task_control::set(&control, "finish").unwrap();
            }
        });
        run_file_job_report(&job, true).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(&job.output).unwrap(), expected);
        let progress: serde_json::Value =
            serde_json::from_slice(&fs::read(&job.progress).unwrap()).unwrap();
        assert_eq!(
            progress["status"],
            if bounded { "done" } else { "recorded" }
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn finish_flv_file_rejects_short_data_offset_and_header_only_streams() {
    let (_, dir) = temp_job("http://127.0.0.1/flv", true, 0, 1);
    let short_offset = dir.join("short-offset.flv");
    fs::write(
        &short_offset,
        b"FLV\x01\x05\x00\x00\x00\x04\x00\x00\x00\x00",
    )
    .unwrap();
    assert!(finish_flv_file(&short_offset).is_err());

    let header_only = dir.join("header-only.flv");
    fs::write(&header_only, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00").unwrap();
    let error = finish_flv_file(&header_only).unwrap_err();
    assert_eq!(error.to_string(), FLV_NO_COMPLETE_MEDIA_TAGS);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sequential_writes_identity_body() {
    let body: &'static [u8] = b"one-connection-payload";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, true, 0, 1);
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn raw_http_header_boundaries_preserve_the_exact_body_and_size_limit() {
    let informational = concat!(
        "HTTP/1.1 100 Continue\r\n\r\n",
        "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n",
    );
    for prefix in ["", informational] {
        for delimiter_at in [4093, 4094, 4095, 8191, 65532, 65533] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let payload = b"body\0\r\n\r\nbytes";
            let mut response = format!(
                "{prefix}HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"boundary\"\r\nX-Padding: ",
                payload.len()
            )
            .into_bytes();
            response.resize(delimiter_at, b'x');
            response.extend_from_slice(b"\r\n\r\n");
            response.extend_from_slice(payload);
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let _ = stream.write_all(&response);
            });
            let (job, dir) = temp_job(&url, true, 0, 1);
            let result = http_get(&job, &parse_http_url(&url).unwrap(), None, &[]);
            if delimiter_at == 65533 {
                let error = result.err().expect("oversized headers must be rejected");
                assert!(error.to_string().contains("response headers truncated"));
            } else {
                let mut response = result.unwrap();
                assert_eq!(response.status, 200);
                assert_eq!(response.content_length, Some(payload.len() as u64));
                assert_eq!(response.etag, "\"boundary\"");
                let mut received = Vec::new();
                response.body.read_to_end(&mut received).unwrap();
                assert_eq!(received, payload, "delimiter at {delimiter_at}");
            }
            server.join().unwrap();
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn raw_http_requires_a_final_response_and_bounds_informational_header_chains() {
    for response in [
        "HTTP/1.1 103 Early Hints\r\n\r\n".to_string(),
        "HTTP/1.1 103 Early Hints\r\n\r\n".repeat(3000),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = reader.get_mut().write_all(response.as_bytes());
        });
        let (job, dir) = temp_job(&url, true, 0, 1);
        let result = http_get(&job, &parse_http_url(&url).unwrap(), None, &[]);
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
        let error = result
            .err()
            .expect("informational headers are not a final response");
        assert!(error.to_string().contains("response headers truncated"));
    }
}

#[test]
fn sequential_rejects_truncated_content_length() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nshort")
            .unwrap();
    });
    let (job, dir) = temp_job(&format!("http://{addr}"), true, 0, 1);
    let error = run_job(&job).unwrap_err().to_string();
    assert!(error.contains("response body length mismatch"), "{error}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn sequential_partial_response_requires_the_complete_tail() {
    for (range, body, length, resume, total, succeeds) in [
        ("0-3/10", "abcd", Some(4), 0, 10, false),
        ("0-3/10", "abcd", Some(4), 0, 0, false),
        ("4-5/10", "ef", Some(2), 4, 10, false),
        ("0-3/10", "abcd", None, 0, 10, false),
        ("0-9/10", "abcdefghij", Some(10), 0, 10, true),
        ("4-9/10", "efghij", Some(6), 4, 10, true),
        ("0-9/10", "abcd", Some(4), 0, 10, false),
        ("0-9/10", "abcd", None, 0, 0, false),
        ("0-9/10", "abcdefghij", None, 0, 0, true),
        ("0-3/*", "abcd", Some(4), 0, 0, false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let length = length
                .map(|n| format!("Content-Length: {n}\r\n"))
                .unwrap_or_default();
            let reply = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {range}\r\n{length}Connection: close\r\n\r\n{body}");
            let _ = reader.get_mut().write_all(reply.as_bytes());
        });
        let (mut job, dir) = temp_job(&url, true, total, 1);
        job.resume_from = resume;
        if resume > 0 {
            fs::write(&job.output, b"abcd-stale-bytes").unwrap();
        }
        let result = download_sequential(&job, None, false);
        server.join().unwrap();
        assert_eq!(result.is_ok(), succeeds, "{range}: {result:?}");
        if succeeds {
            assert_eq!(fs::read(&job.output).unwrap(), b"abcdefghij");
        }
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn empty_resource_probe_falls_back_to_an_unranged_get() {
    for total in [0, 8] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            for attempt in 0..if total == 0 { 2 } else { 1 } {
                let (stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "expected request did not arrive");
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("accept failed: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                    request.push_str(&line);
                }
                let reply = if attempt == 0 {
                    assert!(request.to_lowercase().contains("range: bytes=0-0"));
                    format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                } else {
                    assert!(!request.to_lowercase().contains("range:"));
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                };
                reader.get_mut().write_all(reply.as_bytes()).unwrap();
            }
        });
        let (mut job, dir) = temp_job(&url, false, 0, 1);
        job.etag.clear();
        let result = run_job(&job);
        server.join().unwrap();
        assert_eq!(result.is_ok(), total == 0, "{result:?}");
        if total == 0 {
            assert_eq!(fs::metadata(&job.output).unwrap().len(), 0);
        }
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn head_response_with_content_length_completes_without_a_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let (mut job, dir) = temp_job(&format!("http://{addr}"), true, 0, 1);
    job.method = "HEAD".into();
    // A HEAD reply carries the entity Content-Length but never a body, so the
    // byte-count check must not treat that header as an expected body length.
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), Vec::<u8>::new());
    let _ = fs::remove_dir_all(dir);
}

// The exemption must key off the method that actually reaches the wire, not the
// raw string: `request_method` trims, so a job JSON carrying `" Head"` sends HEAD
// yet would fail the byte-count check against the untrimmed `job.method`.
#[test]
fn head_method_with_surrounding_whitespace_still_completes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let (mut job, dir) = temp_job(&format!("http://{addr}"), true, 0, 1);
    job.method = " Head".into();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), Vec::<u8>::new());
    let _ = fs::remove_dir_all(dir);
}

// The dispatch used to send any non-POST job with a total to `download_ranges`.
// A HEAD range response is 206 + Content-Range with no body, so the range
// workers read zero bytes and the job died as "made no progress after 5
// attempts" even though nothing was ever going to arrive.  HEAD now takes the
// sequential path regardless of the total, which is what this pins.
#[test]
fn head_job_with_a_total_uses_the_sequential_path() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        // A HEAD reply to a Range request: 206 + Content-Range, never a body.
        let response = concat!(
            "HTTP/1.1 206 Partial Content\r\n",
            "Content-Range: bytes 0-9/10\r\n",
            "Content-Length: 10\r\n",
            "Connection: close\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    // sequential = false and total = 10 is exactly the shape that used to be
    // routed to `download_ranges`.
    let (mut job, dir) = temp_job(&format!("http://{addr}"), false, 10, 1);
    job.method = "HEAD".into();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), Vec::<u8>::new());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn sequential_ignores_a_stale_total_when_the_body_has_no_content_length() {
    let body: &[u8] = b"0123456789";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        // Close-delimited body: the response itself declares no size, so a
        // caller-supplied (here deliberately wrong) total must not be used.
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .unwrap();
        stream.write_all(body).unwrap();
    });
    let (job, dir) = temp_job(&format!("http://{addr}"), true, 999, 1);
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn parse_header_meta_recognises_a_decoded_content_encoding() {
    let plain = parse_header_meta("Content-Length: 4").unwrap();
    assert!(!plain.content_encoding);
    assert_eq!(plain.content_length, Some(4));

    let encoded = parse_header_meta("Content-Length: 4\r\nContent-Encoding: gzip").unwrap();
    assert!(encoded.content_encoding);
    assert!(
        parse_header_meta("Content-Encoding: br")
            .unwrap()
            .content_encoding
    );

    // `identity` and an empty value describe the unchanged entity.
    assert!(
        !parse_header_meta("Content-Encoding: identity")
            .unwrap()
            .content_encoding
    );
    assert!(
        !parse_header_meta("Content-Encoding:   ")
            .unwrap()
            .content_encoding
    );
}

#[test]
fn pause_control_stops_before_writing() {
    let body: &'static [u8] = b"0123456789";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    fs::write(&job.control, "pause").unwrap();
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::Pause));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cancel_control_stops_before_writing() {
    let body: &'static [u8] = b"0123456789";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    fs::write(&job.control, "cancel").unwrap();
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::Cancel));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn stalled_http_headers_body_and_chunked_reads_can_stop() {
    stalled_transport_reads_can_stop(false, &["pause", "cancel"]);
}

#[cfg(windows)]
#[test]
#[ignore = "Run explicitly in Windows Sandbox"]
fn winhttp_stalled_headers_body_and_chunked_reads_can_stop() {
    assert_eq!(std::env::var("HLS_VM_ACCEPTANCE").as_deref(), Ok("1"));
    stalled_transport_reads_can_stop(true, &["pause", "cancel"]);
}

#[test]
fn shared_range_stop_interrupts_stalled_transports_and_preserves_pause() {
    stalled_transport_reads_can_stop(false, &["worker_stop", "worker_pause"]);
    #[cfg(windows)]
    stalled_transport_reads_can_stop(true, &["worker_stop", "worker_pause"]);
}

fn stalled_transport_reads_can_stop(via_proxy: bool, actions: &[&str]) {
    use std::sync::mpsc;
    for phase in ["headers", "body", "chunked"] {
        for &action in actions {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let mut stream = reader.into_inner();
                let response: &[u8] = match phase {
                    "headers" => b"HTTP/1.1 200 OK\r\n",
                    "chunked" => {
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n"
                    }
                    _ => b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc",
                };
                stream.write_all(response).unwrap();
                ready_tx.send(()).unwrap();
                // 主线程在断言前释放连接，即使回归也不会留下阻塞的服务线程。
                let _ = release_rx.recv();
            });
            let (mut job, dir) = temp_job(&format!("http://{addr}"), true, 0, 1);
            let shared_stop = Arc::new(AtomicBool::new(false));
            job.range_stop = Some(Arc::clone(&shared_stop));
            if via_proxy {
                job.proxy = format!("http://{addr}");
                job.url = "http://hls-control.example/media.bin".into();
            }
            let worker_job = job.clone();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let _ = done_tx.send(run_job(&worker_job));
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if phase != "headers" {
                let deadline = Instant::now() + Duration::from_secs(5);
                // WinHTTP 可能等待读缓冲区填满；输出创建表示响应头已返回，后续为正文等待。
                while if via_proxy {
                    !job.output.exists()
                } else {
                    fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0) != 3
                } {
                    assert!(Instant::now() < deadline, "body read not reached: {phase}");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            if action.starts_with("worker_") {
                if action == "worker_pause" {
                    fs::write(&job.control, "pause").unwrap();
                }
                shared_stop.store(true, Ordering::SeqCst);
            } else {
                fs::write(&job.control, action).unwrap();
            }
            let result = done_rx.recv_timeout(Duration::from_secs(3));
            let _ = release_tx.send(());
            server.join().unwrap();
            worker.join().unwrap();
            let error = result
                .expect("stalled read did not stop promptly")
                .unwrap_err();
            assert!(
                matches!(
                    (&error, action),
                    (EngineError::Pause, "pause" | "worker_pause")
                        | (EngineError::Cancel, "cancel" | "worker_stop")
                ),
                "{phase}/{action}: {error}"
            );
            if phase != "headers" && !via_proxy {
                assert_eq!(fs::read(&job.output).unwrap(), b"abc");
            }
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn registered_control_token_stops_a_stalled_transfer_without_polling_the_file() {
    for action in ["pause", "cancel"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc")
                .unwrap();
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        let (job, dir) = temp_job(&format!("http://{addr}"), true, 0, 1);
        let registration = crate::task_control::register(&job.control);
        let worker_job = job.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = done_tx.send(run_job(&worker_job));
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0) != 3 {
            assert!(Instant::now() < deadline, "body read not reached");
            thread::sleep(Duration::from_millis(5));
        }
        // Stalled for 600 ms: 50 ms file polling would have opened the
        // control file about a dozen times.
        thread::sleep(Duration::from_millis(600));
        let reads = crate::task_control::file_reads(&job.control).unwrap();
        assert!(reads <= 2, "control file read {reads} times while stalled");
        let stopped_at = Instant::now();
        crate::task_control::set(&job.control, action).unwrap();
        let result = done_rx.recv_timeout(Duration::from_secs(3));
        let latency = stopped_at.elapsed();
        let _ = release_tx.send(());
        server.join().unwrap();
        worker.join().unwrap();
        let error = result.expect("stalled read did not stop").unwrap_err();
        assert!(
            matches!(
                (&error, action),
                (EngineError::Pause, "pause") | (EngineError::Cancel, "cancel")
            ),
            "{action}: {error}"
        );
        assert!(
            latency < Duration::from_millis(900),
            "{action} took {latency:?}"
        );
        // The file is still written for crash recovery and external tools.
        assert_eq!(fs::read_to_string(&job.control).unwrap(), action);
        drop(registration);
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn content_range_parser_accepts_rfc_and_bare_forms() {
    assert_eq!(parse_content_range("bytes 0-7/8"), Some((0, 7, Some(8))));
    assert_eq!(parse_content_range("BYTES 10-19/*"), Some((10, 19, None)));
    assert_eq!(parse_content_range("0-1/2"), Some((0, 1, Some(2))));
    assert_eq!(parse_content_range("bytes */8"), None);
    assert_eq!(parse_content_range(""), None);
    assert!(require_content_range_start(Some("bytes 4-9/10"), 4).is_ok());
    assert!(require_content_range_start(Some("bytes 0-9/10"), 4).is_err());
    assert!(require_content_range_start(None, 0).is_err());
    for header in ["byte界 0-7/8", "🙂🙂", "byte� 0-7/8"] {
        assert_eq!(parse_content_range(header), None);
    }
}

#[test]
fn ipv6_authorities_preserve_host_redirect_and_origin_boundaries() {
    for (url, host, authority) in [
        ("http://[::1]?key=1#ignored", "::1", "[::1]"),
        (
            "https://[2001:DB8::1]:443/a",
            "2001:db8::1",
            "[2001:db8::1]",
        ),
        (
            "http://[::ffff:192.0.2.1]:8080/a",
            "::ffff:c000:201",
            "[::ffff:c000:201]:8080",
        ),
    ] {
        let parsed = parse_http_url(url).unwrap();
        assert_eq!(parsed.host, host);
        assert_eq!(host_header(&parsed), authority);
    }
    assert_eq!(
        parse_http_url("http://[::1]?key=1#ignored").unwrap().path,
        "/?key=1"
    );
    let current = parse_http_url("http://[::1]:8080/dir/file").unwrap();
    assert_eq!(
        resolve_location(&current, "next"),
        "http://[::1]:8080/dir/next"
    );
    assert_eq!(
        resolve_location(&current, "/file"),
        "http://[::1]:8080/file"
    );
    assert_eq!(
        http_origin("http://[0:0:0:0:0:0:0:1]/"),
        http_origin("http://[::1]:80/x")
    );
    assert_ne!(
        http_origin("http://[::1]/"),
        http_origin("http://[::1]:81/")
    );
    assert_eq!(
        request_origin("HTTPS://[2001:DB8::1]:443/a"),
        "https://[2001:db8::1]"
    );
    assert_eq!(request_origin("http://[::1]:8080/a"), "http://[::1]:8080");
    for url in [
        "http://::1/",
        "http://[::1/",
        "http://[::1]extra/",
        "http://[::1]:/",
        "http://[::1]:+80/",
        "http://[::1]:65536/",
        "http://[localhost]/",
        "http://[::1]]/",
        "http://host]/",
        "http://[fe80::1%25eth0]/",
    ] {
        assert!(parse_http_url(url).is_err(), "{url}");
        assert!(request_origin(url).is_empty(), "{url}");
    }
}

#[test]
fn ipv6_loopback_range_redirect_keeps_credentials_on_same_origin() {
    #[cfg(windows)]
    let transports = vec!["raw", "winhttp"];
    #[cfg(not(windows))]
    let transports = vec!["raw"];
    for transport in transports {
        let listener = TcpListener::bind("[::1]:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let head = head.to_ascii_lowercase();
                assert!(head.contains(&format!("host: {address}\r\n")), "{head}");
                assert!(head.contains("range: bytes=2-5\r\n"), "{head}");
                assert!(head.contains("cookie: session=ipv6\r\n"), "{head}");
                assert!(head.contains("authorization: bearer ipv6\r\n"), "{head}");
                let response = if index == 0 {
                    "HTTP/1.1 307 Redirect\r\nLocation: /file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    assert!(head.starts_with("get /file http/1.1\r\n"), "{head}");
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/8\r\nContent-Length: 4\r\nConnection: close\r\n\r\ncdef"
                };
                reader.get_mut().write_all(response.as_bytes()).unwrap();
            }
        });
        let mut job = post_test_job(format!("http://{address}/start"), PathBuf::new());
        job.method = "GET".into();
        job.headers = HashMap::from([
            ("Cookie".into(), "session=ipv6".into()),
            ("Authorization".into(), "Bearer ipv6".into()),
        ]);
        if transport == "winhttp" {
            job.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into();
        }
        let mut fetched = fetch_follow(&job, Some("bytes=2-5")).unwrap();
        assert_eq!(fetched.status, 206, "{transport}");
        assert_eq!(fetched.content_range.as_deref(), Some("bytes 2-5/8"));
        let mut bytes = Vec::new();
        fetched.body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"cdef");
        server.join().unwrap();
    }
}

#[test]
fn host_header_omits_default_ports() {
    let http = parse_http_url("http://cdn.test/file.bin").unwrap();
    assert_eq!(host_header(&http), "cdn.test");
    let query_only = parse_http_url("http://cdn.test?token=abc").unwrap();
    assert_eq!(query_only.host, "cdn.test");
    assert_eq!(query_only.path, "/?token=abc");
    let query_with_url =
        parse_http_url("http://cdn.test?next=https://a.test/file#ignored/path").unwrap();
    assert_eq!(query_with_url.host, "cdn.test");
    assert_eq!(query_with_url.path, "/?next=https://a.test/file");
    let path_with_fragment = parse_http_url("http://cdn.test/file.bin#ignored").unwrap();
    assert_eq!(path_with_fragment.path, "/file.bin");
    let custom = parse_http_url("http://127.0.0.1:8765/api").unwrap();
    assert_eq!(host_header(&custom), "127.0.0.1:8765");
    let https = parse_http_url("https://cdn.test/a").unwrap();
    assert_eq!(host_header(&https), "cdn.test");
    assert!(parse_http_url("http://cdn.test/foo\r\nHost: evil").is_err());
    assert!(!http_fetch_url_allowed("javascript:alert(1)"));
    assert!(!http_fetch_url_allowed("\u{feff}javascript:alert(1)"));
    assert!(!http_fetch_url_allowed("https://cdn.test/a.bin\0.gif"));
    assert!(!http_fetch_url_allowed("http://cdn.test/x\nHost: evil"));
    assert!(http_fetch_url_allowed("HTTPS://cdn.test/a"));
    assert!(!remote_resource_url_allowed("magnet:?xt=urn:btih:abc"));
    assert!(remote_resource_url_allowed("ftp://ftp.test/a.bin"));
    assert!(!remote_resource_url_allowed("javascript:alert(1)"));
    assert!(!remote_resource_url_allowed("ms-msdt:foo"));
    assert!(!remote_resource_url_allowed("file:///C:/Windows/win.ini"));
    assert_eq!(
        parse_http_url("HTTP://cdn.test/file.bin").unwrap().host,
        "cdn.test"
    );
}

#[test]
fn raw_http_requests_close_connection_for_body_end_detection() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_headers(b"body", Arc::clone(&seen));
    assert_eq!(
        fetch_hls_bytes_range(&url, &HashMap::new(), "", 0, 4).unwrap(),
        b"body"
    );
    assert!(seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .any(|line| line == "connection: close"));
}

#[test]
fn header_injection_values_are_not_wire_safe() {
    assert!(header_is_wire_safe("Referer", "https://cdn.test/page"));
    assert!(!header_is_wire_safe("X-Evil", "ok\r\nHost: evil.example"));
    assert!(!header_is_wire_safe("X:Smuggle", "ok"));
    let headers = HashMap::from([("user-agent".into(), "bad\r\nvalue".into())]);
    assert_eq!(request_user_agent(&headers), CHROME_UA);
    assert!(!header_allowed_on_request(
        "Proxy-Authorization",
        "credentials"
    ));
}

#[test]
fn ambiguous_response_framing_is_rejected() {
    for headers in [
        "Content-Length: -1",
        "Content-Length: +1",
        "Content-Length: 18446744073709551616",
        "Content-Length: 1\r\nContent-Length: 2",
        "Content-Length: 1, 2",
        "Transfer-Encoding: chunked\r\nContent-Length: 1",
        "Transfer-Encoding: chunked, chunked",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
        "Content-Range: bytes 0-2/3\r\nContent-Range: bytes 0-2/4",
        "ETag: \"old\"\r\nETag: \"new\"",
    ] {
        assert!(parse_header_meta(headers).is_err(), "{headers}");
    }
    let meta = parse_header_meta("Content-Length: 4, 4\r\nContent-Length: 04").unwrap();
    assert_eq!(meta.content_length, Some(4));
    assert!(
        parse_header_meta("Content-Encoding: br\r\nContent-Encoding: identity")
            .unwrap()
            .content_encoding
    );
}

#[test]
fn range_plan_bounds_work_for_extreme_content_lengths() {
    let chunk = range_chunk_size(u64::MAX, 64, 64 * 1024);
    assert!(u64::MAX.div_ceil(chunk) <= 65_536);
    assert_eq!(range_chunk_size(512 * 1024, 2, 64 * 1024), 64 * 1024);
}

#[test]
fn legacy_replay_keeps_the_primary_origin_across_later_hops() {
    let mut job = post_test_job("https://source.example/file".into(), PathBuf::new());
    job.replay_json = r#"{"cookie":"session=original"}"#.into();
    let replay = job_replay_json(&job);
    let mut headers = headers_for_request(&job, &job.url);
    assert!(headers.keys().any(|key| key.eq_ignore_ascii_case("cookie")));
    let mirror = "https://mirror.example/file";
    drop_cross_origin_secrets(&mut headers, &replay, &job.url, mirror);
    drop_cross_origin_secrets(&mut headers, &replay, mirror, "https://mirror.example/next");
    assert!(!headers.keys().any(|key| key.eq_ignore_ascii_case("cookie")));
}

#[test]
fn relative_redirect_joins_path_directory() {
    let current = parse_http_url("http://cdn.test/dir/file.bin").unwrap();
    assert_eq!(
        resolve_location(&current, "next.bin"),
        "http://cdn.test/dir/next.bin"
    );
    assert_eq!(
        resolve_location(&current, "/abs.bin"),
        "http://cdn.test/abs.bin"
    );
    assert_eq!(
        resolve_location(&current, "https://other.test/x"),
        "https://other.test/x"
    );
    assert_eq!(
        resolve_location(&current, "HTTPS://other.test/x"),
        "HTTPS://other.test/x"
    );
    assert_eq!(
        resolve_location(
            &current,
            "https://other.test/dir/../file.bin?token=a%2Fb&x=../"
        ),
        "https://other.test/file.bin?token=a%2Fb&x=../"
    );
    assert_eq!(
        resolve_location(&current, "//other.test/dir/../file.bin?token=a&amp;b=2"),
        "http://other.test/file.bin?token=a&amp;b=2"
    );
    assert!(resolve_location(&current, "file:///C:/secret").is_empty());
    assert!(resolve_location(&current, "http://cdn.test/x\r\nHost: evil").is_empty());
    assert_eq!(
        resolve_location(&current, "//cdn2.test/x"),
        "http://cdn2.test/x"
    );
    assert!(parse_http_url("http://cdn.test/foo bar").is_err());
    let rooted = parse_http_url("http://cdn.test:8080/file.bin").unwrap();
    assert_eq!(
        resolve_location(&rooted, "next.bin"),
        "http://cdn.test:8080/next.bin"
    );
    let signed = parse_http_url("https://cdn.test/dir/export.bin?next=/wrong/path").unwrap();
    assert!(resolve_location(&signed, "HTTP://cdn.test/file").is_empty());
    for (location, expected) in [
        ("?token=a%2Fb&x=../", "/dir/export.bin?token=a%2Fb&x=../"),
        ("#part", "/dir/export.bin?next=/wrong/path#part"),
        ("next.bin", "/dir/next.bin"),
        (
            "../download/./file.bin?sig=a%2Fb&x=../",
            "/download/file.bin?sig=a%2Fb&x=../",
        ),
        ("/dir/../file.bin", "/file.bin"),
        ("../../file.bin", "/file.bin"),
        ("../", "/"),
        ("%2e%2e/file.bin", "/dir/%2e%2e/file.bin"),
        ("next//file.bin", "/dir/next//file.bin"),
    ] {
        assert_eq!(
            resolve_location(&signed, location),
            format!("https://cdn.test{expected}"),
            "{location}"
        );
    }
}

#[test]
fn relative_redirects_preserve_signed_targets_and_scoped_credentials_across_transports() {
    let mut transports = vec!["raw"];
    #[cfg(windows)]
    transports.push("winhttp");
    if curl_impersonate_exe().is_some() {
        transports.push("curl");
    }
    for transport in transports {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for response in [
                "HTTP/1.1 302 Found\r\nLocation: ?token=a%2Fb&b=2\r\nSet-Cookie: unscoped=one; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 307 Redirect\r\nLocation: ../download/./file.bin?sig=a%2Fb&x=../\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfile",
            ] {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                requests.push(head);
                reader.get_mut().write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        let mut job = post_test_job(
            format!("{origin}/dir/export.bin?next=/wrong/path"),
            PathBuf::new(),
        );
        job.method = "GET".into();
        job.headers.clear();
        if transport == "winhttp" {
            job.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into();
        }
        job.replay_json = serde_json::json!({
            "_task_url": job.url,
            "request_contexts": {
                origin.clone(): {
                    "cookies": [
                        { "name": "dir", "value": "one", "domain": "127.0.0.1", "path": "/dir/" },
                        { "name": "download", "value": "two", "domain": "127.0.0.1", "path": "/download/" }
                    ],
                    "url_contexts": {
                        format!("{origin}/dir/export.bin?token=a%2Fb&b=2"): {
                            "request_headers": { "Authorization": "Bearer query" }
                        },
                        format!("{origin}/download/file.bin?sig=a%2Fb&x=../"): {
                            "request_headers": { "Authorization": "Bearer final" }
                        }
                    }
                }
            }
        })
        .to_string();
        let mut fetched = if transport == "curl" {
            fetch_curl_follow(&job, None)
                .expect("curl transport available")
                .unwrap()
        } else {
            fetch_follow(&job, None).unwrap()
        };
        assert_eq!(fetched.status, 200, "{transport}");
        let mut bytes = Vec::new();
        fetched.body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"file");
        let requests = server.join().unwrap();
        for (head, target) in requests.iter().zip([
            "/dir/export.bin?next=/wrong/path",
            "/dir/export.bin?token=a%2Fb&b=2",
            "/download/file.bin?sig=a%2Fb&x=../",
        ]) {
            assert!(
                head.starts_with(&format!("GET {target} HTTP/1.1\r\n")),
                "{transport}: {head}"
            );
        }
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer query\r\n"),
            "{transport}: {}",
            requests[1]
        );
        let last = requests[2].to_ascii_lowercase();
        assert!(
            last.contains("authorization: bearer final\r\n"),
            "{transport}: {last}"
        );
        assert!(
            last.contains("cookie: download=two\r\n"),
            "{transport}: {last}"
        );
        assert!(!last.contains("dir=one"), "{transport}: {last}");
        assert!(!last.contains("unscoped=one"), "{transport}: {last}");
    }
}

#[test]
fn post_redirects_preserve_or_discard_the_body_across_transports() {
    let mut transports = vec!["raw"];
    #[cfg(windows)]
    transports.push("winhttp");
    if curl_impersonate_exe().is_some() {
        transports.push("curl");
    }
    for transport in transports {
        for status in [301, 302, 303, 307, 308] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (sent, received) = std::sync::mpsc::channel();
            let server = thread::spawn(move || {
                let mut requests = Vec::new();
                for index in 0..3 {
                    let (stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut head = String::new();
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                        head.push_str(&line);
                    }
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    requests.push((head, body));
                    let response = match index {
                        0 => format!("HTTP/1.1 {status} Redirect\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                        1 => "HTTP/1.1 308 Redirect\r\nLocation: /file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                        _ => "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfile".into(),
                    };
                    reader.get_mut().write_all(response.as_bytes()).unwrap();
                }
                let _ = sent.send(requests);
            });
            let (_, dir) = temp_job("http://example.test/", true, 0, 1);
            let body_path = dir.join("request.bin");
            fs::write(&body_path, b"export=one").unwrap();
            let url = format!("http://{address}/export");
            let mut job = post_test_job(url, body_path);
            if transport == "winhttp" {
                job.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into();
            }
            job.replay_json = serde_json::json!({
                "_task_url": job.url,
                "request_headers": { "Content-Type": "application/x-www-form-urlencoded" }
            })
            .to_string();
            let mut fetched = if transport == "curl" {
                fetch_curl_follow(&job, None)
                    .expect("curl transport available")
                    .unwrap()
            } else {
                fetch_follow(&job, None).unwrap()
            };
            assert_eq!(fetched.status, 200, "{transport} {status}");
            let mut output = Vec::new();
            fetched.body.read_to_end(&mut output).unwrap();
            assert_eq!(output, b"file");
            let requests = received.recv_timeout(Duration::from_secs(10)).unwrap();
            server.join().unwrap();
            assert!(requests[0].0.starts_with("POST "));
            assert_eq!(requests[0].1, b"export=one");
            for (head, body) in &requests[1..] {
                if status <= 303 {
                    assert!(head.starts_with("GET "), "{transport} {status}: {head}");
                    assert!(body.is_empty(), "{transport} {status}: body replayed");
                    assert!(
                        !head.to_ascii_lowercase().contains("content-type:"),
                        "{transport} {status}: stale body header"
                    );
                } else {
                    assert!(head.starts_with("POST "), "{transport} {status}: {head}");
                    assert_eq!(body, b"export=one");
                }
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
fn cross_origin_redirect_does_not_forward_cookie() {
    let seen = Arc::new(Mutex::new(String::new()));
    let dest = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::clone(&seen);
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut cookie = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("cookie:") {
                        cookie = line;
                    }
                }
                *seen.lock().unwrap_or_else(|err| err.into_inner()) = cookie;
                let mut stream = reader.into_inner();
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nping",
                );
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    };
    let src = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dest = dest.clone();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {dest}/file.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes());
            }
        });
        format!("http://127.0.0.1:{}/start.bin", addr.port())
    };
    let (mut job, dir) = temp_job(&src, true, 4, 1);
    job.headers.insert("Cookie".into(), "sid=secret".into());
    job.etag.clear();
    run_job(&job).unwrap();
    let cookie = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert!(
        !cookie.to_ascii_lowercase().contains("sid=secret"),
        "redirect forwarded cookie: {cookie}"
    );
    assert_eq!(fs::read(&job.output).unwrap(), b"ping");
    let _ = fs::remove_dir_all(dir);
}

fn serve_206_without_range(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_206_wrong_range(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() - 1,
                body.len(),
                body.len().saturating_sub(1)
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_206_wrong_total(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut range_start = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                    range_start = spec
                        .split_once('-')
                        .and_then(|(start, _)| start.parse().ok())
                        .unwrap_or(0);
                }
            }
            let slice = &body[range_start.min(body.len() - 1)..];
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {range_start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() - 1,
                body.len() + 1,
                slice.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(slice);
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[test]
fn missing_content_range_on_206_is_range_unsupported() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let url = serve_206_without_range(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 3);
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::RangeUnsupported(_)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mismatched_content_range_start_is_range_unsupported() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let url = serve_206_wrong_range(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 3);
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::RangeUnsupported(_)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mismatched_content_range_total_is_range_unsupported() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let url = serve_206_wrong_total(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 3);
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::RangeUnsupported(_)));
    assert!(err.to_string().contains("Content-Range total"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn range_worker_rejects_inconsistent_partial_response_before_checkpoint() {
    for (range, length) in [("0-3/10", 10), ("0-9/10", 4), ("0-9/10", 0)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            let _ = write!(stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {range}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(&b"abcdefghij"[..length]);
        });
        let (job, dir) = temp_job(&url, false, 10, 1);
        let result = run_job(&job);
        server.join().unwrap();
        let saved = load_completed_ranges(&job).unwrap_or_default();
        fs::remove_dir_all(dir).unwrap();
        assert!(
            matches!(result, Err(EngineError::RangeUnsupported(_))),
            "{range}, length={length}: {result:?}"
        );
        assert!(
            saved.is_empty(),
            "invalid metadata must never become a durable range"
        );
    }
}

#[test]
fn chunked_range_requires_a_complete_terminator_before_checkpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        reader.get_mut().write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ndata").unwrap();
    });
    let (job, dir) = temp_job(&url, false, 4, 1);
    assert!(run_job(&job).is_err());
    server.join().unwrap();
    assert!(load_completed_ranges(&job).unwrap_or_default().is_empty());
    fs::remove_dir_all(dir).unwrap();
}

fn serve_chunked(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            let header =
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(format!("{:x}\r\n", body.len()).as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.write_all(b"\r\n0\r\n\r\n");
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[test]
fn chunked_body_is_decoded_without_writing_framing() {
    let body: &'static [u8] = b"hello-chunked";
    let url = serve_chunked(body);
    let (job, dir) = temp_job(&url, true, 0, 1);
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let _ = fs::remove_dir_all(dir);
}

fn serve_recording_ranges(body: &'static [u8], seen: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = Some(value.trim().to_string());
                }
            }
            if let Some(value) = range.clone() {
                seen.lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(value);
            }
            let mut stream = reader.into_inner();
            if let Some(value) = range {
                let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                let (start_text, end_text) = spec.split_once('-').unwrap();
                let start: usize = start_text.parse().unwrap();
                let end: usize = if end_text.is_empty() {
                    body.len() - 1
                } else {
                    end_text.parse().unwrap()
                };
                let actual_end = end.min(body.len() - 1);
                let slice = &body[start..=actual_end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{actual_end}/{}\r\nContent-Length: {}\r\nETag: \"native-test\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    body.len(),
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_counting_range_payload(body: &'static [u8], payload_bytes: Arc<AtomicU64>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = Some(value.trim().to_string());
                }
            }
            let mut stream = reader.into_inner();
            if let Some(value) = range {
                let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                let (start_text, end_text) = spec.split_once('-').unwrap();
                let start: usize = start_text.parse().unwrap();
                let end: usize = if end_text.is_empty() {
                    body.len() - 1
                } else {
                    end_text.parse().unwrap()
                };
                let slice = &body[start..=end.min(body.len() - 1)];
                payload_bytes.fetch_add(slice.len() as u64, Ordering::SeqCst);
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len() - 1,
                    body.len(),
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                payload_bytes.fetch_add(body.len() as u64, Ordering::SeqCst);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_recording_headers(body: &'static [u8], seen: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                let normalized = line.trim().to_ascii_lowercase();
                if let Some(value) = normalized.strip_prefix("range:") {
                    range = Some(value.trim().to_string());
                }
                seen.lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(normalized);
            }
            let mut stream = reader.into_inner();
            if let Some(value) = range {
                let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                let (start_text, end_text) = spec.split_once('-').unwrap();
                let start: usize = start_text.parse().unwrap();
                let end: usize = end_text.parse().unwrap();
                let slice = &body[start..=end.min(body.len() - 1)];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len() - 1,
                    body.len(),
                    slice.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
            }
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_capped_ranges(body: &'static [u8], cap: usize, seen: Arc<Mutex<Vec<usize>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut requested: Option<(usize, usize)> = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                    requested = spec
                        .split_once('-')
                        .and_then(|(start, end)| Some((start.parse().ok()?, end.parse().ok()?)));
                }
            }
            let Some((start, requested_end)) = requested else {
                continue;
            };
            seen.lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(start);
            let actual_end = requested_end
                .min(start.saturating_add(cap.saturating_sub(1)))
                .min(body.len() - 1);
            let slice = &body[start..=actual_end];
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{actual_end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                slice.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(slice);
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_empty_ranges(total: usize, attempts: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut start = 0usize;
            let mut end = total.saturating_sub(1);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                    if let Some((from, to)) = spec.split_once('-') {
                        start = from.parse().unwrap_or(0);
                        end = to.parse().unwrap_or(end);
                    }
                }
            }
            attempts.fetch_add(1, Ordering::SeqCst);
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(header.as_bytes());
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn serve_transient_429_ranges(
    body: &'static [u8],
    attempts: Arc<AtomicUsize>,
    payload_bytes: Arc<AtomicU64>,
    retry_times: Arc<Mutex<Vec<Instant>>>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut requested = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    let spec = value.trim().strip_prefix("bytes=").unwrap_or("");
                    requested = spec.split_once('-').and_then(|(start, end)| {
                        Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?))
                    });
                }
            }
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            retry_times.lock().unwrap().push(Instant::now());
            let mut stream = reader.into_inner();
            if attempt < 2 {
                let _ = stream.write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            let Some((start, requested_end)) = requested else {
                continue;
            };
            let actual_end = requested_end.min(body.len() - 1);
            let slice = &body[start..=actual_end];
            payload_bytes.fetch_add(slice.len() as u64, Ordering::SeqCst);
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{actual_end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                slice.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(slice);
            if payload_bytes.load(Ordering::SeqCst) >= body.len() as u64 {
                break;
            }
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[test]
fn range_resume_skips_sidecar_covered_chunks() {
    let body: &'static [u8] = Box::leak(
        (0..70 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_ranges(body, Arc::clone(&seen));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    let first_end = 64 * 1024 - 1;
    fs::write(&job.output, &body[..=first_end]).unwrap();
    fs::write(
        job.progress.with_file_name("native-engine.ranges.json"),
        format!(
            r#"{{"version":2,"resource_key":"{}","etag":"\"native-test\"","total":{},"ranges":[[0,65535]]}}"#,
            job.resource_key, job.total
        ),
    )
    .unwrap();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let ranges = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert!(
        ranges.iter().all(|item| !item.starts_with("bytes=0-")),
        "covered first chunk was requested again: {ranges:?}"
    );
    assert!(
        ranges.iter().any(|item| item.starts_with("bytes=65536-")),
        "remaining chunk was not requested: {ranges:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn range_request_sends_strong_etag_as_if_range() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_headers(body, Arc::clone(&seen));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    run_job(&job).unwrap();
    let headers = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert!(
        headers
            .iter()
            .any(|item| item == "if-range: \"native-test\""),
        "If-Range header missing: {headers:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn poisoned_etag_is_not_sent_as_if_range() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_headers(body, Arc::clone(&seen));
    let (mut job, dir) = temp_job(&url, false, body.len() as u64, 2);
    job.etag = "\"native-test\"\r\nX-Injected: 1".into();
    run_job(&job).unwrap();
    let headers = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert!(
        headers.iter().all(|item| !item.contains("x-injected")),
        "If-Range smuggled a header: {headers:?}"
    );
    assert!(
        headers.iter().all(|item| !item.starts_with("if-range:")),
        "poisoned ETag must not become If-Range: {headers:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn request_method_is_allowlisted() {
    assert_eq!(sanitize_http_method("POST"), "POST");
    assert_eq!(sanitize_http_method("head"), "HEAD");
    assert_eq!(sanitize_http_method("CONNECT"), "GET");
    assert_eq!(sanitize_http_method("GET\r\nHost: evil"), "GET");
    assert_eq!(sanitize_http_method(""), "GET");
    let mut job = Job {
        url: "http://127.0.0.1/".into(),
        headers: HashMap::new(),
        output: PathBuf::new(),
        connections: 1,
        chunk_bytes: 1,
        total: 0,
        sequential: false,
        resume_from: 0,
        proxy: String::new(),
        resource_key: String::new(),
        etag: String::new(),
        last_modified: String::new(),
        control: PathBuf::new(),
        progress: PathBuf::new(),
        method: "CONNECT".into(),
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: String::new(),
        curl_body_limit: None,
        range_stop: None,
        installer_download: false,
        origin_boundary: String::new(),
    };
    assert_eq!(request_method(&job), "GET");
    job.method = "POST".into();
    assert_eq!(request_method(&job), "POST");
}

#[test]
fn capped_range_responses_resume_at_the_next_byte() {
    let body: &'static [u8] = Box::leak(
        (0..70 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_capped_ranges(body, 4096, Arc::clone(&seen));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 1);
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let starts = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert_eq!(starts.first(), Some(&0));
    assert!(starts.windows(2).all(|pair| pair[1] > pair[0]));
    assert!(starts.contains(&(64 * 1024)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn empty_range_responses_stop_after_bounded_retries() {
    let body: &'static [u8] = b"never-sent";
    let attempts = Arc::new(AtomicUsize::new(0));
    let url = serve_empty_ranges(body.len(), Arc::clone(&attempts));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 1);
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::Failed(_)));
    assert!(err.to_string().contains("made no progress"));
    assert_eq!(attempts.load(Ordering::SeqCst), MAX_RANGE_ATTEMPTS as usize);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn transient_429_backoff_recovers_without_duplicate_payload_bytes() {
    let body: &'static [u8] = Box::leak(
        (0..256 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let payload_bytes = Arc::new(AtomicU64::new(0));
    let retry_times = Arc::new(Mutex::new(Vec::new()));
    let url = serve_transient_429_ranges(
        body,
        Arc::clone(&attempts),
        Arc::clone(&payload_bytes),
        Arc::clone(&retry_times),
    );
    let (job, dir) = temp_job(&url, false, body.len() as u64, 1);

    run_job(&job).unwrap();

    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert!(attempts.load(Ordering::SeqCst) >= 6);
    assert_eq!(payload_bytes.load(Ordering::SeqCst), body.len() as u64);
    let times = retry_times.lock().unwrap();
    assert!(times[1].duration_since(times[0]) >= Duration::from_secs(1));
    assert!(times[2].duration_since(times[1]) >= Duration::from_secs(1));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn shared_retry_deadline_never_shortens_and_remains_interruptible() {
    let (job, dir) = temp_job("http://127.0.0.1/fixture", false, 1, 1);
    let scheduler = RangeScheduler::new(Vec::new(), 2);
    scheduler.defer_requests(Duration::from_secs(60));
    let deadline = *scheduler.retry_not_before.lock().unwrap();
    scheduler.defer_requests(Duration::from_secs(1));
    assert_eq!(*scheduler.retry_not_before.lock().unwrap(), deadline);
    let stop = AtomicBool::new(false);
    for shared_stop in [false, true] {
        stop.store(shared_stop, Ordering::SeqCst);
        fs::write(&job.control, "pause").unwrap();
        assert!(matches!(
            scheduler.wait_for_request(&job, &stop),
            Err(EngineErrorCode::Pause)
        ));
        assert!(matches!(
            wait_before_range_retry(&job, &stop, 1),
            Err(EngineErrorCode::Pause)
        ));
        fs::write(&job.control, "cancel").unwrap();
        assert!(matches!(
            scheduler.wait_for_request(&job, &stop),
            Err(EngineErrorCode::Cancel)
        ));
        assert!(matches!(
            wait_before_range_retry(&job, &stop, 1),
            Err(EngineErrorCode::Cancel)
        ));
    }
    fs::write(&job.control, "run").unwrap();
    assert!(matches!(
        scheduler.wait_for_request(&job, &stop),
        Err(EngineErrorCode::Cancel)
    ));
    assert!(matches!(
        wait_before_range_retry(&job, &stop, 1),
        Err(EngineErrorCode::Cancel)
    ));
    assert_eq!(
        parse_header_meta("Retry-After: 12\r\n")
            .unwrap()
            .retry_after,
        Some(Duration::from_secs(12))
    );
    assert!(parse_header_meta("Retry-After: invalid\r\n")
        .unwrap()
        .retry_after
        .is_none());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn partial_range_checkpoint_tracks_durable_cursor() {
    let body: &'static [u8] = b"durable-partial-range";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 1);
    let mut file = BufWriter::with_capacity(FILE_WRITE_BUFFER, File::create(&job.output).unwrap());
    file.write_all(&body[..8]).unwrap();
    let completed = RangeCheckpoints::new(Vec::new());
    persist_range_progress(&job, &mut file, &completed, 0, 8).unwrap();
    assert_eq!(load_completed_ranges(&job), Some(vec![(0, 7)]));
    assert_eq!(fs::read(&job.output).unwrap(), body[..8]);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn concurrent_checkpoint_prefixes_commit_together_and_failed_commit_stays_untrusted() {
    let body = b"two-range-prefix";
    let (job, dir) = temp_job("http://127.0.0.1/fixture", false, body.len() as u64, 2);
    let mut first = BufWriter::new(File::create(&job.output).unwrap());
    let mut second = BufWriter::new(OpenOptions::new().write(true).open(&job.output).unwrap());
    first.write_all(&body[..8]).unwrap();
    second.seek(SeekFrom::Start(8)).unwrap();
    second.write_all(&body[8..]).unwrap();
    second.flush().unwrap();
    let checkpoints = RangeCheckpoints::new(Vec::new());
    checkpoints
        .pending
        .lock()
        .unwrap()
        .push((8, body.len() as u64 - 1));
    persist_range_progress(&job, &mut first, &checkpoints, 0, 8).unwrap();
    assert_eq!(
        load_completed_ranges(&job),
        Some(vec![(0, body.len() as u64 - 1)])
    );
    assert_eq!(fs::read(&job.output).unwrap(), body);
    persist_range_progress(&job, &mut second, &checkpoints, 8, body.len() as u64).unwrap();
    assert!(checkpoints.pending.lock().unwrap().is_empty());

    fs::remove_file(completed_ranges_path(&job)).unwrap();
    fs::create_dir(completed_ranges_path(&job)).unwrap();
    let failed = RangeCheckpoints::new(Vec::new());
    assert!(persist_range_progress(&job, &mut first, &failed, 0, 8).is_err());
    assert!(failed.durable.lock().unwrap().is_empty());
    assert!(load_completed_ranges(&job).is_none());
    drop(first);
    drop(second);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mismatched_resource_checkpoint_is_discarded() {
    let body: &'static [u8] = Box::leak(
        (0..70 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_ranges(body, Arc::clone(&seen));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    let first_end = 64 * 1024 - 1;
    fs::write(&job.output, &body[..=first_end]).unwrap();
    fs::write(
        completed_ranges_path(&job),
        format!(
            r#"{{"version":2,"resource_key":"different-resource","etag":"\"native-test\"","total":{},"ranges":[[0,65535]]}}"#,
            job.total
        ),
    )
    .unwrap();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let ranges = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert!(
        ranges.iter().any(|item| item.starts_with("bytes=0-")),
        "stale checkpoint incorrectly skipped byte zero: {ranges:?}"
    );
    assert!(!completed_ranges_path(&job).exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn truncated_checkpoint_downloads_missing_data_instead_of_publishing_zeroes() {
    let body: &'static [u8] = Box::leak(
        (0..70 * 1024)
            .map(|index| (index % 251 + 1) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_ranges(body, Arc::clone(&seen));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    fs::write(&job.output, &body[..16 * 1024]).unwrap();
    save_completed_ranges(&job, &[(0, job.total - 1)]).unwrap();

    run_job(&job).unwrap();

    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert!(!seen.lock().unwrap().is_empty());
    assert!(!completed_ranges_path(&job).exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn known_size_without_strong_validator_probes_before_reusing_checkpoint() {
    let body: &'static [u8] = Box::leak(vec![42; 70 * 1024].into_boxed_slice());
    for etag in ["", "W/\"native-test\""] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let url = serve_recording_ranges(body, Arc::clone(&seen));
        let (mut job, dir) = temp_job(&url, false, body.len() as u64, 2);
        let prefix = 64 * 1024;
        fs::write(&job.output, &body[..prefix]).unwrap();
        save_completed_ranges(&job, &[(0, prefix as u64 - 1)]).unwrap();
        job.etag = etag.to_string();

        run_job(&job).unwrap();

        assert_eq!(fs::read(&job.output).unwrap(), body);
        let ranges = seen.lock().unwrap();
        assert_eq!(ranges.first().map(String::as_str), Some("bytes=0-0"));
        let transferred: usize = ranges
            .iter()
            .map(|range| {
                let (start, end) = range
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                end.parse::<usize>().unwrap() - start.parse::<usize>().unwrap() + 1
            })
            .sum();
        assert_eq!(transferred, 1 + body.len() - prefix);
        assert!(!completed_ranges_path(&job).exists());
        drop(ranges);
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn completed_checkpoint_is_removed_without_network_work() {
    let body: &'static [u8] = b"already-complete-payload";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_ranges(body, Arc::clone(&seen));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    fs::write(&job.output, body).unwrap();
    fs::write(
        completed_ranges_path(&job),
        format!(
            r#"{{"version":2,"resource_key":"{}","etag":"\"native-test\"","total":{},"ranges":[[0,{}]]}}"#,
            job.resource_key,
            job.total,
            job.total - 1
        ),
    )
    .unwrap();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert!(seen
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .is_empty());
    assert!(!completed_ranges_path(&job).exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn range_success_path_transfers_zero_extra_payload_bytes() {
    let body: &'static [u8] = Box::leak(
        (0..70 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let payload = Arc::new(AtomicU64::new(0));
    let url = serve_counting_range_payload(body, Arc::clone(&payload));
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    let first_end = 64 * 1024 - 1;
    fs::write(&job.output, &body[..=first_end]).unwrap();
    fs::write(
        completed_ranges_path(&job),
        format!(
            r#"{{"version":2,"resource_key":"{}","etag":"\"native-test\"","total":{},"ranges":[[0,65535]]}}"#,
            job.resource_key, job.total
        ),
    )
    .unwrap();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let transferred = payload.load(Ordering::SeqCst);
    assert_eq!(
        transferred,
        (body.len() - 65536) as u64,
        "covered prefix was downloaded again: {transferred}"
    );
    payload.store(0, Ordering::SeqCst);
    fs::write(
        completed_ranges_path(&job),
        format!(
            r#"{{"version":2,"resource_key":"{}","etag":"\"native-test\"","total":{},"ranges":[[0,{}]]}}"#,
            job.resource_key,
            job.total,
            job.total - 1
        ),
    )
    .unwrap();
    run_job(&job).unwrap();
    assert_eq!(
        payload.load(Ordering::SeqCst),
        0,
        "complete Range checkpoint must transfer 0 extra payload bytes"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn checkpoint_replace_keeps_latest_ranges() {
    let body: &'static [u8] = b"checkpoint-replace";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 1);
    save_completed_ranges(&job, &[(0, 3)]).unwrap();
    save_completed_ranges(&job, &[(0, 7)]).unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(completed_ranges_path(&job)).unwrap()).unwrap();
    assert_eq!(saved["ranges"], serde_json::json!([[0, 7]]));
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn winhttp_reads_content_range_header() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 1);
    let mut fetched = winhttp::get(&job, &url, Some("bytes=4-9"), &[]).unwrap();
    let mut received = Vec::new();
    fetched.body.read_to_end(&mut received).unwrap();
    assert_eq!(fetched.status, 206);
    assert_eq!(fetched.content_range.as_deref(), Some("bytes 4-9/36"));
    assert_eq!(received, b"efghij");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn sequential_job_deletes_range_sidecar() {
    let body: &'static [u8] = b"sequential-clears-sidecar";
    let url = serve_body(body);
    let (job, dir) = temp_job(&url, true, 0, 1);
    let sidecar = job.progress.with_file_name("native-engine.ranges.json");
    fs::write(&sidecar, r#"{"ranges":[[0,1]]}"#).unwrap();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert!(!sidecar.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn post_job_stays_sequential_and_does_not_send_range() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let body: &'static [u8] = b"post-body-ok";
    let url = serve_recording_ranges(body, Arc::clone(&seen));
    let (mut job, dir) = temp_job(&url, false, body.len() as u64, 4);
    job.method = " Post ".into();
    job.total = 0;
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert!(seen
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .is_empty());
    let _ = fs::remove_dir_all(dir);
}

fn serve_full_body_ignoring_range(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 200 OK\r\nETag: \"changed\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

/// 模拟 Python http.server 一类"完全不支持 Range"的服务器：返回 200 整包且不给 ETag。
fn serve_full_body_ignoring_range_without_etag(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[test]
fn fresh_download_falls_back_to_sequential_when_server_ignores_range() {
    let body: &'static [u8] = b"range-less-server-payload-0123456789";
    let url = serve_full_body_ignoring_range_without_etag(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 3);
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn range_worker_preserves_the_only_full_download_response() {
    for (known_length, connections) in [(true, 1), (false, 1), (true, 2), (false, 2)] {
        let body: Vec<u8> = (0..192 * 1024).map(|index| (index % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/export?token=a%2Fb+z",
            listener.local_addr().unwrap()
        );
        let served = body.clone();
        let server = thread::spawn(move || {
            let mut responses = Vec::new();
            let mut requests = Vec::new();
            // All workers reach the server before any can stop its peers.
            for _ in 0..connections {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                    request.push_str(&line);
                }
                requests.push(request);
                responses.push(reader.into_inner());
            }
            drop(listener);
            let length = if known_length {
                format!("Content-Length: {}\r\n", served.len())
            } else {
                String::new()
            };
            for mut response in responses {
                let _ = write!(
                    response,
                    "HTTP/1.1 200 OK\r\n{length}ETag: \"native-test\"\r\nConnection: close\r\n\r\n"
                );
                let _ = response.write_all(&served);
            }
            requests
        });
        // Known length and a strong validator skip the initial Range probe.
        let (mut job, dir) = temp_job(&url, false, body.len() as u64, connections);
        job.headers
            .insert("Authorization".into(), "Bearer one-use".into());
        let result = run_job(&job);
        let requests = server.join().unwrap();
        let output = fs::read(&job.output).ok();
        fs::remove_dir_all(dir).unwrap();
        assert!(
            result.is_ok(),
            "known_length={known_length}, connections={connections}: {result:?}"
        );
        assert_eq!(output.as_deref(), Some(body.as_slice()));
        assert_eq!(requests.len(), connections);
        assert!(requests.iter().any(|request| request
            .to_ascii_lowercase()
            .contains("range: bytes=0-65535\r\n")));
        for request in requests {
            assert!(request.starts_with("GET /export?token=a%2Fb+z HTTP/1.1\r\n"));
            assert!(request
                .to_ascii_lowercase()
                .contains("authorization: bearer one-use\r\n"));
        }
    }
}

#[test]
fn range_worker_full_response_rejects_changed_validators() {
    for etag in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nETag: \"changed\"\r\nLast-Modified: Wed, 04 Nov 2026 00:00:00 GMT\r\nConnection: close\r\n\r\nnew!");
        });
        let (mut job, dir) = temp_job(&url, false, 4, 1);
        if !etag {
            job.etag.clear();
            job.last_modified = "Tue, 03 Nov 2026 00:00:00 GMT".into();
        }
        let result = run_job(&job);
        server.join().unwrap();
        let output = fs::read(&job.output).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(
            matches!(result, Err(EngineError::RangeUnsupported(_))),
            "{result:?}"
        );
        assert_eq!(output, vec![0; 4]);
    }
}

#[test]
fn range_worker_full_response_honors_pause_and_cancel() {
    for command in ["pause", "cancel"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (job, dir) = temp_job(&url, false, 4, 1);
        let control = job.control.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            fs::write(control, command).unwrap();
            let _ = reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nETag: \"native-test\"\r\nConnection: close\r\n\r\nbody");
        });
        let result = run_job(&job);
        server.join().unwrap();
        let output = fs::read(&job.output).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(
            matches!(
                (&result, command),
                (Err(EngineError::Pause), "pause") | (Err(EngineError::Cancel), "cancel")
            ),
            "{result:?}"
        );
        assert_eq!(output, vec![0; 4]);
    }
}

#[test]
fn non_range_probe_preserves_the_only_download_response() {
    for known_length in [true, false] {
        let body: Vec<u8> = (0..192 * 1024).map(|index| (index % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/export?token=a%2Fb+z",
            listener.local_addr().unwrap()
        );
        let served = body.clone();
        // The endpoint disappears after its first response, like a consumed token.
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
                request.push_str(&line);
            }
            let length = if known_length {
                format!("Content-Length: {}\r\n", served.len())
            } else {
                String::new()
            };
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n"
            );
            let _ = reader.get_mut().write_all(&served);
            request
        });
        let (mut job, dir) = temp_job(&url, false, 0, 4);
        job.etag.clear();
        job.headers
            .insert("Authorization".into(), "Bearer one-use".into());
        let result = run_job(&job);
        let request = server.join().unwrap();
        let output = fs::read(&job.output).ok();
        fs::remove_dir_all(dir).unwrap();
        assert!(result.is_ok(), "known_length={known_length}: {result:?}");
        assert_eq!(output.as_deref(), Some(body.as_slice()));
        assert!(request.starts_with("GET /export?token=a%2Fb+z HTTP/1.1\r\n"));
        assert!(request
            .to_ascii_lowercase()
            .contains("range: bytes=0-0\r\n"));
        assert!(request
            .to_ascii_lowercase()
            .contains("authorization: bearer one-use\r\n"));
    }
}

#[test]
fn invalid_checkpoint_restarts_sequentially_when_server_ignores_range() {
    let body: &'static [u8] = b"range-less-server-payload-0123456789";
    let url = serve_full_body_ignoring_range_without_etag(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    fs::write(&job.output, b"stale-prefix").unwrap();
    save_completed_ranges(&job, &[(0, job.total - 1)]).unwrap();

    run_job(&job).unwrap();

    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert!(!completed_ranges_path(&job).exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn partial_download_still_fails_when_server_ignores_range() {
    // 已有保留片段时，200 整包无法按续传偏移拼接，必须继续失败而不是污染文件。
    let body: &'static [u8] = b"range-less-server-payload-0123456789";
    let url = serve_full_body_ignoring_range_without_etag(body);
    let (job, dir) = temp_job(&url, false, body.len() as u64, 2);
    fs::write(&job.output, &body[..8]).unwrap();
    fs::write(
        completed_ranges_path(&job),
        format!(
            r#"{{"version":2,"resource_key":"{}","etag":"\"native-test\"","total":{},"ranges":[[0,7]]}}"#,
            job.resource_key, job.total
        ),
    )
    .unwrap();
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::RangeUnsupported(_)));
    let output = fs::read(&job.output).unwrap();
    // download_ranges 会先 set_len(total) 预分配，所以文件长度就是 total；
    // 关键是已保留前缀未被 200 整包覆盖，其余部分仍是零填充。
    assert_eq!(output.len(), body.len());
    assert_eq!(&output[..8], &body[..8], "reserved prefix must survive");
    assert!(
        output[8..].iter().all(|byte| *byte == 0),
        "200 body must not be stitched into the reserved file: {output:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn etag_change_range_200_does_not_stitch_new_body() {
    let old: &'static [u8] = b"old-payload-aaaaaaaaaaaaaaaaaaaa";
    let new_body: &'static [u8] = b"NEW-PAYLOAD-bbbbbbbbbbbbbbbbbbbb";
    let url = serve_full_body_ignoring_range(new_body);
    let (job, dir) = temp_job(&url, false, old.len() as u64, 2);
    let prefix = &old[..16];
    fs::write(&job.output, prefix).unwrap();
    fs::write(
        completed_ranges_path(&job),
        format!(
            r#"{{"version":2,"resource_key":"{}","etag":"\"native-test\"","total":{},"ranges":[[0,15]]}}"#,
            job.resource_key, job.total
        ),
    )
    .unwrap();
    let err = run_job(&job).unwrap_err();
    assert!(matches!(&err, EngineError::RangeUnsupported(_)));
    let output = fs::read(&job.output).unwrap();
    assert_eq!(&output[..prefix.len()], prefix);
    assert_ne!(
        output.as_slice(),
        new_body,
        "If-Range miss must not replace the reserved payload with a 200 body"
    );
    assert!(
        !output
            .windows(b"NEW-PAYLOAD".len())
            .any(|window| window == b"NEW-PAYLOAD"),
        "If-Range miss stitched the new identity into the reserved file: {output:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn changed_206_identity_never_stitches_into_a_saved_prefix() {
    for (validator, response_validator, changed) in [
        ("etag", "\"new-entity\"", true),
        ("etag", "W/\"native-test\"", true),
        ("etag", "\"native-test\"", false),
        ("etag", "", false),
        ("modified", "Thu, 22 Oct 2026 10:00:00 GMT", true),
        ("modified", "Wed, 21 Oct 2026 10:00:00 GMT", false),
        ("modified", "", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
        let (job, dir) = temp_job(&url, false, 96 * 1024, 1);
        let mut job = job;
        let prefix_len = 64 * 1024;
        let old_prefix = vec![b'a'; prefix_len];
        let tail = vec![b'b'; 32 * 1024];
        if validator == "modified" {
            job.etag.clear();
            job.last_modified = "Wed, 21 Oct 2026 10:00:00 GMT".into();
        }
        fs::write(&job.output, &old_prefix).unwrap();
        save_completed_ranges(&job, &[(0, prefix_len as u64 - 1)]).unwrap();
        let server_tail = tail.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                headers.push_str(&line);
            }
            assert!(headers.contains("Range: bytes=65536-98303"), "{headers}");
            assert!(headers.contains("If-Range:"), "{headers}");
            let field = if validator == "etag" {
                "ETag"
            } else {
                "Last-Modified"
            };
            let header = if response_validator.is_empty() {
                String::new()
            } else {
                format!("{field}: {response_validator}\r\n")
            };
            let mut stream = reader.into_inner();
            let _ = write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 65536-98303/98304\r\nContent-Length: 32768\r\n{header}Connection: close\r\n\r\n");
            let _ = stream.write_all(&server_tail);
        });
        let result = run_job(&job);
        server.join().unwrap();
        let output = fs::read(&job.output).unwrap();
        assert_eq!(&output[..prefix_len], old_prefix);
        if changed {
            assert!(
                matches!(result, Err(EngineError::RangeUnsupported(ref message)) if message.starts_with("resource identity changed:")),
                "{validator}/{response_validator}: changed entity must not be accepted: {result:?}"
            );
            assert!(
                output[prefix_len..].iter().all(|byte| *byte == 0),
                "changed entity bytes were written"
            );
            assert_eq!(
                load_completed_ranges(&job),
                Some(vec![(0, prefix_len as u64 - 1)])
            );
        } else {
            result.unwrap();
            assert_eq!(&output[prefix_len..], tail);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn mirrors_fall_back_when_primary_fails() {
    let body: &'static [u8] = b"mirror-payload";
    let good = serve_body(body);
    let (mut job, dir) = temp_job(
        "http://127.0.0.1:1/missing.bin",
        false,
        body.len() as u64,
        1,
    );
    job.mirrors = vec![good];
    job.sequential = true;
    job.total = 0;
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unknown_size_probe_enables_range_workers() {
    let body: &'static [u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = serve_recording_ranges(body, Arc::clone(&seen));
    let (mut job, dir) = temp_job(&url, false, 0, 3);
    job.etag.clear();
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let ranges = seen.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert!(
        ranges.iter().any(|item| item == "bytes=0-0"),
        "probe Range missing: {ranges:?}"
    );
    assert!(
        ranges
            .iter()
            .any(|item| item.starts_with("bytes=") && item.as_str() != "bytes=0-0"),
        "Range workers never ran: {ranges:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mirrors_skip_identity_mismatch() {
    let good: &'static [u8] = b"0123456789";
    let bad: &'static [u8] = b"nope";
    let bad_url = serve_body(bad);
    let good_url = serve_body(good);
    let (mut job, dir) = temp_job(
        "http://127.0.0.1:1/missing.bin",
        false,
        good.len() as u64,
        1,
    );
    job.mirrors = vec![bad_url, good_url];
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), good);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn browser_profile_fills_chrome_ua() {
    let mut headers = HashMap::new();
    apply_browser_profile(&mut headers);
    assert!(headers.get("User-Agent").unwrap().contains("Chrome/146"));
    assert_eq!(headers.get("Accept").map(String::as_str), Some("*/*"));
    headers.insert("User-Agent".into(), "CustomAgent/1".into());
    apply_browser_profile(&mut headers);
    assert_eq!(headers.get("User-Agent").unwrap(), "CustomAgent/1");
}

#[test]
fn cloudflare_403_retries_without_cf_bm() {
    check_cloudflare_replay_retry("http");
}

#[cfg(windows)]
#[test]
#[ignore = "Requires bundled curl-impersonate; isolated loopback fixture"]
fn curl_transport_403_retries_replayed_cookies() {
    assert!(curl_impersonate_exe().is_some(), "bundled curl required");
    check_cloudflare_replay_retry("curl");
}

#[cfg(windows)]
#[test]
#[ignore = "Run explicitly in Windows Sandbox"]
fn winhttp_403_retries_replayed_cookies() {
    assert_eq!(std::env::var("HLS_VM_ACCEPTANCE").as_deref(), Ok("1"));
    check_cloudflare_replay_retry("winhttp");
}

fn check_cloudflare_replay_retry(transport: &str) {
    for context in [
        "headers",
        "cookie",
        "request_headers",
        "scoped",
        "cookie_jar",
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::clone(&seen);
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let mut cookie = String::new();
                let mut ua = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("cookie:") {
                        cookie = value.trim().to_string();
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("user-agent:") {
                        ua = value.trim().to_string();
                    }
                }
                recorded
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push((cookie.clone(), ua));
                let mut stream = reader.into_inner();
                if cookie.contains("__cf_bm") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let body = b"ok";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body);
                }
            }
        });
        let url = format!("http://127.0.0.1:{}/file.bin", addr.port());
        let mut headers = HashMap::new();
        headers.insert(
            "Cookie".into(),
            "__cf_bm=stale; __cflb=pool-a; session=ok".into(),
        );
        let (mut job, dir) = temp_job(&url, true, 0, 1);
        job.headers = headers.clone();
        if context != "headers" {
            let cookie = headers.get("Cookie").unwrap();
            let origin = crate::credentials::request_origin(&url);
            let value = match context {
                "cookie" => serde_json::json!({"cookie": cookie}),
                "request_headers" => serde_json::json!({"request_headers": {"Cookie": cookie}}),
                "scoped" => {
                    serde_json::json!({"request_contexts": {origin: {"cookie": cookie}}})
                }
                "cookie_jar" => serde_json::json!({"request_contexts": {origin: {"cookies": [
                    {"name":"__cf_bm", "value":"stale", "domain":"127.0.0.1", "path":"/"},
                    {"name":"__cflb", "value":"pool-a", "domain":"127.0.0.1", "path":"/"},
                    {"name":"session", "value":"ok", "domain":"127.0.0.1", "path":"/"}
                ]}}}),
                _ => unreachable!(),
            };
            job.replay_json = crate::credentials::bind_replay_source_url(&value.to_string(), &url);
        }
        let replay = job.replay_json.clone();
        if transport == "winhttp" {
            job.proxy = format!("http://{addr}");
        }
        let result = if transport == "curl" {
            fetch_curl_follow(&job, None).expect("curl transport available")
        } else {
            fetch_follow(&job, None)
        };
        let mut fetched = result.unwrap_or_else(|error| panic!("{transport}/{context}: {error:?}"));
        assert_eq!(fetched.status, 200, "{transport}/{context}");
        let mut body = Vec::new();
        fetched.body.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"ok", "{transport}/{context}");
        assert_eq!(
            job.replay_json, replay,
            "saved replay must remain unchanged"
        );
        let seen = seen.lock().unwrap_or_else(|err| err.into_inner());
        assert_eq!(seen.len(), 2, "{transport}/{context}");
        assert!(seen[0].0.contains("__cf_bm"));
        assert!(!seen[1].0.contains("__cf_bm"));
        assert!(seen[1].0.contains("__cflb=pool-a"));
        assert!(seen[1].0.contains("session=ok"));
        assert!(seen[0].1.contains("chrome/146") || seen[0].1.contains("Chrome/146"));
        let stripped = strip_stale_cloudflare_cookies(&headers).unwrap();
        assert_eq!(stripped.get("Cookie").unwrap(), "__cflb=pool-a; session=ok");
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Requires bundled curl-impersonate; isolated loopback fixture"]
fn curl_transport_preserves_browser_cookies_and_rejects_truncated_body() {
    assert!(
        curl_impersonate_exe().is_some(),
        "bundled curl-impersonate required"
    );
    for case in ["complete", "truncated", "trailer", "range-overflow"] {
        let truncated = case == "truncated";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/media.ts", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
                request.push_str(&line);
            }
            let response: &[u8] = if truncated {
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nok"
            } else if case == "trailer" {
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nETag: initial\r\nTrailer: ETag\r\n\r\n2\r\nok\r\n0\r\nETag: trailer\r\n\r\n"
            } else if case == "range-overflow" {
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-18446744073709551615/*\r\nConnection: close\r\n\r\nok"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            };
            reader.get_mut().write_all(response).unwrap();
            request
        });
        let (mut job, dir) = temp_job(&url, true, 0, 1);
        // 使用下载时才解密注入的请求上下文，而不只检查预先填好的 Job 头。
        job.replay_json = serde_json::json!({
            "cookie": "__cf_bm=valid; __cflb=pool-a; session=ok",
            "referer": "https://page.test/watch",
            "user_agent": "Browser fixture",
        })
        .to_string();
        let result = fetch_curl_follow(&job, None).expect("curl transport available");
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(
            request.contains("cookie: __cf_bm=valid; __cflb=pool-a; session=ok\r\n"),
            "{request}"
        );
        assert!(
            request.contains("referer: https://page.test/watch\r\n"),
            "{request}"
        );
        if case == "range-overflow" {
            assert!(
                matches!(result, Err(EngineError::Failed(ref error)) if error.contains("Content-Range length overflow"))
            );
        } else if truncated {
            let mut fetched = result.unwrap();
            assert!(
                fetched.body.read_to_end(&mut Vec::new()).is_err(),
                "HTTP 200 with an incomplete body must fail"
            );
        } else {
            let mut fetched = result.unwrap();
            assert_eq!(fetched.status, 200);
            if case == "trailer" {
                assert_eq!(fetched.etag, "initial");
            }
            let mut body = Vec::new();
            fetched.body.read_to_end(&mut body).unwrap();
            assert_eq!(body, b"ok");
            let Body::Curl(body) = &fetched.body else {
                panic!("expected curl stream");
            };
            let temporary = body.dir.clone();
            drop(fetched);
            assert!(
                !temporary.exists(),
                "successful curl temp directory must be released"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Requires bundled curl-impersonate; isolated loopback fixture"]
fn curl_transport_range_body_limit_uses_decoded_bytes_and_stops_before_eof() {
    use std::sync::mpsc;
    assert!(curl_impersonate_exe().is_some(), "bundled curl required");
    for case in [
        "gzip-valid",
        "gzip-bad-checksum",
        "gzip-oversize",
        "chunked-oversize",
        "length-oversize",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/media.ts", listener.local_addr().unwrap());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut stream = reader.into_inner();
            // 固定 gzip 夹具：线上压缩长度大于范围长度，合法响应不可误判。
            let gzip_valid: &[u8] = &[
                31, 139, 8, 0, 0, 0, 0, 0, 2, 10, 51, 52, 50, 54, 49, 53, 51, 183, 0, 0, 175, 218,
                224, 154, 8, 0, 0, 0,
            ];
            let gzip_oversize: &[u8] = &[
                31, 139, 8, 0, 0, 0, 0, 0, 2, 10, 51, 52, 50, 54, 49, 53, 51, 183, 176, 4, 0, 38,
                57, 244, 203, 9, 0, 0, 0,
            ];
            let mut bad_checksum = gzip_valid.to_vec();
            bad_checksum[20] ^= 1;
            let (framing, body) = match case {
                "gzip-valid" => (
                    "Content-Encoding: gzip\r\nContent-Length: 28\r\n",
                    gzip_valid,
                ),
                "gzip-oversize" => (
                    "Content-Encoding: gzip\r\nContent-Length: 29\r\n",
                    gzip_oversize,
                ),
                "gzip-bad-checksum" => (
                    "Content-Encoding: gzip\r\nContent-Length: 28\r\n",
                    bad_checksum.as_slice(),
                ),
                "chunked-oversize" => {
                    ("Transfer-Encoding: chunked\r\n", &b"9\r\n123456789\r\n"[..])
                }
                _ => ("Content-Length: 64\r\n", &b"123456789"[..]),
            };
            write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-7/8\r\n{framing}Connection: close\r\n\r\n").unwrap();
            stream.write_all(body).unwrap();
            ready_tx.send(()).unwrap();
            if !case.starts_with("gzip-") {
                let _ = release_rx.recv();
            }
        });
        let (mut job, dir) = temp_job(&url, true, 0, 1);
        job.curl_body_limit = Some(8);
        let worker_job = job.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let worker_range = if case.starts_with("gzip-") {
            None
        } else {
            Some("bytes=0-7")
        };
        let worker = thread::spawn(move || {
            let result = fetch_via_curl_impersonate(&worker_job, worker_range, &[])
                .unwrap()
                .and_then(|mut fetched| {
                    let mut bytes = Vec::new();
                    fetched
                        .body
                        .read_to_end(&mut bytes)
                        .map_err(|error| EngineError::Failed(error.to_string()))?;
                    Ok((fetched.content_length, bytes))
                });
            let _ = done_tx.send(result);
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = done_rx.recv_timeout(Duration::from_secs(3));
        let _ = release_tx.send(());
        server.join().unwrap();
        worker.join().unwrap();
        let result = result.expect("curl must reject oversize before EOF");
        if case == "gzip-valid" {
            let (length, body) = result.unwrap();
            assert_eq!(body, b"12345678");
            assert_eq!(length, None);
        } else {
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("{case}: oversized response accepted"),
            };
            assert!(
                error.to_string().contains(if case == "gzip-bad-checksum" {
                    "transfer failed"
                } else {
                    "byte range response body exceeds 8"
                }),
                "{case}: {error}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Requires bundled curl-impersonate; isolated loopback fixture"]
fn curl_transport_stalled_headers_and_body_obey_pause_and_cancel() {
    use std::sync::mpsc;
    assert!(
        curl_impersonate_exe().is_some(),
        "bundled curl-impersonate required"
    );
    for action in ["pause", "cancel"] {
        for phase in ["headers", "body"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/media.ts", listener.local_addr().unwrap());
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let mut stream = reader.into_inner();
                let response: &[u8] = if phase == "headers" {
                    b"HTTP/1.1 200 OK\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc"
                };
                stream.write_all(response).unwrap();
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            let (job, dir) = temp_job(&url, true, 0, 1);
            let worker_job = job.clone();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let result = fetch_via_curl_impersonate(&worker_job, None, &[])
                    .unwrap()
                    .and_then(|mut fetched| {
                        fetched
                            .body
                            .read_to_end(&mut Vec::new())
                            .map(|_| ())
                            .map_err(|error| {
                                check_job_control(&worker_job)
                                    .err()
                                    .unwrap_or_else(|| EngineError::Failed(error.to_string()))
                            })
                    });
                let _ = done_tx.send(result);
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            fs::write(&job.control, action).unwrap();
            // 服务端只有收到释放信号才结束；结果必须在网络释放之前返回。
            let result = done_rx.recv_timeout(Duration::from_secs(3));
            let _ = release_tx.send(());
            server.join().unwrap();
            worker.join().unwrap();
            let error = match result.expect("stalled curl did not stop promptly") {
                Err(error) => error,
                Ok(_) => panic!("control signal was ignored"),
            };
            assert!(
                matches!(
                    (&error, action),
                    (EngineError::Pause, "pause") | (EngineError::Cancel, "cancel")
                ),
                "{phase}/{action}: {error}"
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
fn hls_entity_fetch_rejects_a_truncated_successful_http_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/media.ts", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });
    let result = fetch_hls_bytes(&url, &HashMap::new(), "");
    server.join().unwrap();
    assert!(
        result.is_err(),
        "a truncated media entity cannot be published as a complete segment"
    );
}

#[test]
fn media_entity_stop_preserves_pause_and_cancel() {
    media_entity_stop(false);
}

#[cfg(windows)]
#[test]
#[ignore = "Run explicitly in Windows Sandbox"]
fn winhttp_media_entity_stop_preserves_pause_and_cancel() {
    assert_eq!(std::env::var("HLS_VM_ACCEPTANCE").as_deref(), Ok("1"));
    media_entity_stop(true);
}

fn media_entity_stop(via_proxy: bool) {
    use std::sync::mpsc;
    for ranged in [false, true] {
        for action in ["pause", "cancel"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let response: &[u8] = if ranged {
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-5/6\r\nContent-Length: 6\r\n\r\nabc"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc"
                };
                reader.get_mut().write_all(response).unwrap();
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            let (job, dir) = temp_job(&format!("http://{address}/media.ts"), true, 0, 1);
            let control = job.control.clone();
            let proxy = if via_proxy {
                format!("http://{address}")
            } else {
                String::new()
            };
            let url = if via_proxy {
                "http://hls-control.example/media.ts".to_string()
            } else {
                job.url
            };
            let (done_tx, done_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let context = crate::net_policy::ThrottleContext {
                    control,
                    ..Default::default()
                };
                let result = crate::net_policy::with_throttle_context(Some(context), || {
                    if ranged {
                        fetch_hls_bytes_range(&url, &HashMap::new(), &proxy, 0, 6)
                    } else {
                        fetch_hls_bytes(&url, &HashMap::new(), &proxy).map(|(_, bytes)| bytes)
                    }
                });
                let _ = done_tx.send(result);
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            fs::write(&job.control, action).unwrap();
            let result = done_rx.recv_timeout(Duration::from_secs(3));
            let _ = release_tx.send(());
            server.join().unwrap();
            worker.join().unwrap();
            let error = result
                .expect("media entity did not stop before server release")
                .unwrap_err();
            assert!(
                matches!(
                    (&error, action),
                    (EngineError::Pause, "pause") | (EngineError::Cancel, "cancel")
                ),
                "range={ranged}, proxy={via_proxy}, action={action}: {error}"
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Run explicitly in Windows Sandbox"]
fn winhttp_proxy_downloads_ranges_posts_and_head_without_changing_bytes() {
    assert_eq!(std::env::var("HLS_VM_ACCEPTANCE").as_deref(), Ok("1"));
    let bytes: &'static [u8] = Box::leak(
        (0..180_000)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    for sequential in [true, false] {
        let proxy = serve_body(bytes);
        let (mut job, dir) = temp_job(
            "http://hls-control.example/file.bin",
            sequential,
            bytes.len() as u64,
            4,
        );
        job.proxy = proxy;
        run_job(&job).unwrap();
        assert_eq!(fs::read(&job.output).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }
    for method in ["POST", "HEAD"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(first.starts_with(method));
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(value) = header_value(&line, "Content-Length") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            if method == "POST" {
                let mut sent = vec![0; length];
                reader.read_exact(&mut sent).unwrap();
                assert_eq!(sent, b"payload=actual-request");
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n")
                .unwrap();
            if method == "POST" {
                reader.get_mut().write_all(b"ok").unwrap();
            }
        });
        let (mut job, dir) = temp_job("http://hls-control.example/method", true, 0, 1);
        job.proxy = format!("http://{address}");
        job.method = method.into();
        if method == "POST" {
            job.body_path = dir.join("request-body");
            fs::write(&job.body_path, b"payload=actual-request").unwrap();
        }
        let result = run_job(&job);
        server.join().unwrap();
        result.unwrap();
        assert_eq!(
            fs::read(&job.output).unwrap(),
            if method == "POST" {
                b"ok".as_slice()
            } else {
                b""
            }
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn curl_impersonate_uses_the_bundled_v7_layout() {
    let root = std::env::temp_dir().join(format!(
        "hls-v7-curl-layout-{}-{}",
        std::process::id(),
        NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let tool = root
        .join("tools")
        .join("curl-impersonate")
        .join("curl-impersonate.exe");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(&tool, b"fixture").unwrap();
    assert_eq!(
        curl_impersonate_near(&root).as_deref(),
        Some(tool.as_path())
    );
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
#[ignore = "Requires bundled curl-impersonate; isolated loopback fixture"]
fn curl_transport_streams_before_eof_and_drop_releases_the_connection() {
    use std::sync::mpsc;
    assert!(curl_impersonate_exe().is_some(), "bundled curl required");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/media.ts", listener.local_addr().unwrap());
    let (release_tx, release_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        drop(reader);
        stream.write_all(b"HTTP/1.1 103 Early Hints\r\nETag: ignored\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: final\r\n\r\nabc").unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        stream.read(&mut [0]).unwrap_or(0)
    });
    let (job, dir) = temp_job(&url, true, 0, 1);
    let (done_tx, done_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut fetched = fetch_curl_follow(&job, None).unwrap().unwrap();
        let mut first = [0; 3];
        fetched.body.read_exact(&mut first).unwrap();
        let Body::Curl(body) = &fetched.body else {
            panic!("expected curl pipe");
        };
        let temporary = body.dir.clone();
        let status = fetched.status;
        let etag = fetched.etag.clone();
        drop(fetched);
        let _ = done_tx.send((status, etag, first, temporary.exists()));
    });
    let result = done_rx.recv_timeout(Duration::from_secs(3));
    let _ = release_tx.send(());
    let remaining = server.join().unwrap();
    worker.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
    let (status, etag, first, temporary_exists) = result.expect("must stream before server EOF");
    assert_eq!(status, 200);
    assert_eq!(etag, "final");
    assert_eq!(&first, b"abc");
    assert!(!temporary_exists);
    assert_eq!(
        remaining, 0,
        "early drop must close curl's server connection"
    );
}

/// Fake curl for the browser-identity pipe: the last argument's final path
/// segment names a case directory beside the script holding `head` (the
/// dumped headers), `chunk` × `count` (stdout body) and `tail` (`hang`
/// execs a long sleep so the pid stays the body writer; `wait` exits once
/// `release` exists). The script is written once so concurrent forks in
/// other tests cannot keep a write handle open on it (ETXTBSY).
#[cfg(unix)]
fn fake_curl_script() -> &'static Path {
    static SCRIPT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("hls-fake-curl-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let script = root.join("curl");
        fs::write(
            &script,
            "#!/bin/sh\n\
             h=; u=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; u=\"$a\"; done\n\
             d=\"$(dirname \"$0\")/${u##*/}\"\n\
             echo $$ > \"$d/pid\"\n\
             cat \"$d/head\" > \"$h\"\n\
             n=$(cat \"$d/count\"); i=0\n\
             while [ \"$i\" -lt \"$n\" ]; do cat \"$d/chunk\"; i=$((i+1)); done\n\
             case \"$(cat \"$d/tail\")\" in\n\
             hang) exec sleep 30 ;;\n\
             wait) while [ ! -f \"$d/release\" ]; do sleep 0.02; done ;;\n\
             esac\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        thread::sleep(Duration::from_millis(100));
        script
    })
}

/// Native requests to this origin get 403, so `fetch` falls back to curl,
/// which the override routes to the fake script.
#[cfg(unix)]
fn fake_curl_case(head: &str, chunk: &[u8], count: usize, tail: &str) -> (String, PathBuf) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!(
        "http://127.0.0.1:{}/",
        listener.local_addr().unwrap().port()
    );
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = reader.into_inner().write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let script = fake_curl_script();
    let name = format!("case-{}", NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed));
    let case = script.parent().unwrap().join(&name);
    fs::create_dir_all(&case).unwrap();
    fs::write(case.join("head"), head).unwrap();
    fs::write(case.join("chunk"), chunk).unwrap();
    fs::write(case.join("count"), count.to_string()).unwrap();
    fs::write(case.join("tail"), tail).unwrap();
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap()
        .push((origin.clone(), script.to_path_buf()));
    (format!("{origin}{name}"), case)
}

#[cfg(unix)]
fn pid_alive(case: &Path) -> bool {
    let pid = fs::read_to_string(case.join("pid")).unwrap();
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
fn wait_for_len(path: &Path, len: u64) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if fs::metadata(path).is_ok_and(|meta| meta.len() >= len) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

#[cfg(unix)]
#[test]
fn curl_pipe_streams_before_exit_and_rejects_short_entity() {
    let head = "HTTP/1.1 200 OK\r\nContent-Length: 8192\r\nETag: \"native-test\"\r\n\r\n";
    let (url, case) = fake_curl_case(head, &[7u8; 4096], 1, "wait");
    let (job, dir) = temp_job(&url, true, 0, 1);
    let output = job.output.clone();
    let worker = thread::spawn(move || run_job(&job));
    // Half the declared body is on disk while curl is still running.
    assert!(
        wait_for_len(&output, 4096),
        "first chunk not streamed to disk"
    );
    assert!(pid_alive(&case), "curl must still be running");
    assert!(!worker.is_finished());
    // curl then exits cleanly with only half the declared entity.
    fs::write(case.join("release"), "").unwrap();
    let error = worker.join().unwrap().unwrap_err();
    assert!(
        error.to_string().contains("truncated") || error.to_string().contains("mismatch"),
        "{error}"
    );
    fs::remove_dir_all(dir).unwrap();
    let _ = fs::remove_dir_all(case);
}

#[cfg(unix)]
#[test]
fn curl_pipe_streams_full_entity_and_validates_exit() {
    let head = "HTTP/1.1 200 OK\r\nContent-Length: 12288\r\nETag: \"native-test\"\r\n\r\n";
    let (url, case) = fake_curl_case(head, &[3u8; 4096], 3, "wait");
    let (job, dir) = temp_job(&url, true, 0, 1);
    let output = job.output.clone();
    let worker = thread::spawn(move || run_job(&job));
    // The final bytes are held until curl's exit status is known, but the
    // earlier ones are already written.
    assert!(wait_for_len(&output, 8192), "body not streamed before exit");
    assert!(pid_alive(&case));
    fs::write(case.join("release"), "").unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(fs::read(&output).unwrap(), vec![3u8; 12288]);
    fs::remove_dir_all(dir).unwrap();
    let _ = fs::remove_dir_all(case);
}

#[cfg(unix)]
#[test]
fn curl_pipe_obeys_task_rate_limit_per_chunk() {
    let head = "HTTP/1.1 200 OK\r\nContent-Length: 49152\r\n\r\n";
    let (url, case) = fake_curl_case(head, &[9u8; 8192], 6, "none");
    let (job, dir) = temp_job(&url, true, 0, 1);
    let task_id = format!(
        "fake-curl-{}",
        NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed)
    );
    crate::net_policy::configure_scoped_limit(&format!("task:{task_id}"), 32);
    let context = crate::net_policy::ThrottleContext {
        task_id: task_id.clone(),
        control: job.control.clone(),
        ..Default::default()
    };
    let started = Instant::now();
    let result = crate::net_policy::with_throttle_context(Some(context), || run_job(&job));
    let elapsed = started.elapsed();
    crate::net_policy::clear_scoped_limit(&format!("task:{task_id}"));
    result.unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), vec![9u8; 49152]);
    // 48 KiB at 32 KiB/s from an empty bucket takes ~1.5 s; the fake curl
    // itself finishes immediately, so the wait is the limiter's.
    assert!(elapsed >= Duration::from_millis(1200), "{elapsed:?}");
    fs::remove_dir_all(dir).unwrap();
    let _ = fs::remove_dir_all(case);
}

#[cfg(unix)]
#[test]
fn curl_pipe_cancel_mid_stream_kills_curl_and_frees_slot() {
    let head = "HTTP/1.1 200 OK\r\nContent-Length: 65536\r\n\r\n";
    let (url, case) = fake_curl_case(head, &[1u8; 8192], 1, "hang");
    let (job, dir) = temp_job(&url, true, 0, 1);
    let control = job.control.clone();
    let output = job.output.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let _ = done_tx.send(run_job(&job));
    });
    assert!(wait_for_len(&output, 8192), "chunk not streamed");
    assert!(pid_alive(&case));
    fs::write(&control, "cancel").unwrap();
    let result = done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cancel must not wait for curl to finish");
    worker.join().unwrap();
    assert!(matches!(result, Err(EngineError::Cancel)), "{result:?}");
    assert!(!pid_alive(&case), "curl child must be killed and reaped");
    // The task's curl slot is free again: a cap-1 acquire succeeds at once.
    let permit = thread::spawn(move || {
        crate::curl_slots::acquire(&control, 1, usize::MAX, || Err::<(), _>(()))
    })
    .join()
    .unwrap();
    assert!(permit.is_ok(), "curl slot leaked after cancel");
    drop(permit);
    fs::remove_dir_all(dir).unwrap();
    let _ = fs::remove_dir_all(case);
}

#[cfg(unix)]
#[test]
fn curl_pipe_identity_mismatch_writes_nothing() {
    let head = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-8195/8196\r\nContent-Length: 8192\r\nETag: \"changed\"\r\n\r\n";
    let (url, case) = fake_curl_case(head, &[5u8; 8192], 1, "none");
    let (mut job, dir) = temp_job(&url, true, 8196, 1);
    fs::write(&job.output, b"keep").unwrap();
    job.resume_from = 4;
    let error = download_sequential(&job, None, false).unwrap_err();
    assert!(matches!(error, EngineError::RangeUnsupported(_)), "{error}");
    assert_eq!(fs::read(&job.output).unwrap(), b"keep");
    fs::remove_dir_all(dir).unwrap();
    let _ = fs::remove_dir_all(case);
}

#[test]
fn probe_206_unknown_total_falls_back_to_sequential_instead_of_one_byte_total() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/*\r\nContent-Length: 1\r\nConnection: close\r\n\r\nX"
            );
        }
    });
    let (job, dir) = temp_job(&format!("http://{addr}/stream.bin"), false, 0, 4);
    let (probe, _fetched) = probe_resource_response(&job).unwrap();
    server.join().unwrap();
    assert_eq!(
        probe.total, None,
        "206 with Content-Range bytes 0-0/* must not treat 1-byte Content-Length as total size"
    );
    assert!(
        !probe.accept_ranges,
        "206 with unknown total length must disable parallel range splitting"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn curl_proxy_for_system_lookup_covers_all_variants() {
    assert_eq!(
        curl_proxy_for_system_lookup(Ok(None)),
        Some(CurlProxyPlan::Direct)
    );
    for url in [
        "http://127.0.0.1:7890",
        "HTTP://proxy.local:8080",
        "socks4://127.0.0.1:1080",
        "socks4a://127.0.0.1:1080",
        "socks5://user:pass@127.0.0.1:1080",
        "socks5h://[::1]:1080",
    ] {
        assert_eq!(
            curl_proxy_for_system_lookup(Ok(Some(url.into()))),
            Some(CurlProxyPlan::Config(url.into())),
            "{url}"
        );
    }
    for rejected in [
        Ok(Some("https://proxy.example:443".into())),
        Ok(Some("HTTPS://proxy.example:443".into())),
        Ok(Some("http://proxy.example:8080\r\n".into())),
        Ok(Some("http://".into())),
        Ok(Some("ftp://proxy.example:21".into())),
        Ok(Some("not-a-url".into())),
        Err("WinINet lookup failed".into()),
    ] {
        assert_eq!(
            curl_proxy_for_system_lookup(rejected.clone()),
            None,
            "{rejected:?}"
        );
    }
}

#[test]
fn apply_curl_proxy_args_formats_direct_arg_and_escaped_config() {
    let args_of = |plan: &CurlProxyPlan| {
        let mut cmd = std::process::Command::new("curl");
        let config = apply_curl_proxy_args(&mut cmd, plan);
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        (args, config)
    };

    assert_eq!(
        args_of(&CurlProxyPlan::Direct),
        (vec!["--noproxy".into(), "*".into()], None)
    );
    assert_eq!(
        args_of(&CurlProxyPlan::Arg("http://127.0.0.1:8080".into())),
        (
            vec![
                "--noproxy".into(),
                "".into(),
                "-x".into(),
                "http://127.0.0.1:8080".into(),
            ],
            None
        )
    );
    assert_eq!(
        args_of(&CurlProxyPlan::Config(
            r#"http://u"name:p\w@127.0.0.1:8080"#.into()
        )),
        (
            vec!["--noproxy".into(), "".into()],
            Some("proxy = \"http://u\\\"name:p\\\\w@127.0.0.1:8080\"\n".into())
        )
    );
}

#[test]
fn system_proxy_curl_impersonate_propagates_pause_and_cancel() {
    let prefix = format!(
        "https://system-proxy-control-{}.invalid/",
        NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed)
    );
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((prefix.clone(), PathBuf::from("fake-curl-unused")));

    for (command, expect_pause) in [("pause", true), ("cancel", false)] {
        let (mut job, dir) = temp_job(&format!("{prefix}file.bin"), true, 0, 1);
        job.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into();
        fs::write(&job.control, command).unwrap();
        let status_or_err = fetch_via_curl_impersonate(&job, None, &[])
            .map(|result| result.map(|fetched| fetched.status));
        fs::remove_dir_all(dir).unwrap();
        if expect_pause {
            assert!(
                matches!(status_or_err, Some(Err(EngineError::Pause))),
                "expected Pause, got {status_or_err:?}"
            );
        } else {
            assert!(
                matches!(status_or_err, Some(Err(EngineError::Cancel))),
                "expected Cancel, got {status_or_err:?}"
            );
        }
    }

    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &prefix);
}

#[test]
fn active_split_allows_same_session_splitting_when_server_accepts_ranges_without_etag() {
    let (mut job, dir) = temp_job("http://127.0.0.1/", false, 1024 * 1024, 4);
    for (etag, modified, expected) in [
        ("", "", true),
        ("W/\"weak-v1\"", "", true),
        ("\"strong-v1\"", "", true),
        ("\"poisoned\"\r\nInjected: 1", "", false),
        ("", "bad\nmodified", false),
    ] {
        job.etag = etag.into();
        job.last_modified = modified.into();
        assert_eq!(
            active_split_minimum_for_session(&job, true, None),
            expected.then_some(256 * 1024),
            "etag={etag:?}, modified={modified:?}"
        );
        assert_eq!(
            active_split_minimum_for_session(&job, true, Some("0")),
            None
        );
    }
    job.etag.clear();
    job.last_modified.clear();
    job.total = 0;
    assert_eq!(active_split_minimum_for_session(&job, true, None), None);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn same_session_tail_split_without_etag_completes_exact_body() {
    let total_len = 8 * 1024 * 1024usize;
    let last_start = total_len - range_chunk_size(total_len as u64, 2, total_len as u64) as usize;
    let body: Arc<[u8]> = Arc::from(
        (0..total_len)
            .map(|index| ((index * 31 + 7) % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let range_requests = Arc::new(Mutex::new(Vec::<(usize, usize)>::new()));
    let recorded = Arc::clone(&range_requests);
    let server_body = Arc::clone(&body);
    let helper = Arc::new((Mutex::new(false), Condvar::new()));
    let done = Arc::new(AtomicBool::new(false));
    let server_done = Arc::clone(&done);

    let server = thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let body = Arc::clone(&server_body);
            let recorded = Arc::clone(&recorded);
            let split_seen = Arc::clone(&helper);
            if server_done.load(Ordering::Acquire) {
                break;
            }
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut range = None;
                let mut saw_if_range = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("range:") {
                        range = Some(value.trim().to_string());
                    }
                    if lower.starts_with("if-range:") {
                        saw_if_range = true;
                    }
                }
                assert!(
                    !saw_if_range,
                    "empty validator must not synthesize an If-Range header"
                );
                let mut stream = reader.into_inner();
                let Some(spec) = range.and_then(|v| v.strip_prefix("bytes=").map(str::to_string))
                else {
                    return;
                };
                let (start_s, end_s) = spec.split_once('-').unwrap();
                let start: usize = start_s.parse().unwrap();
                let end: usize = end_s.parse::<usize>().unwrap().min(body.len() - 1);
                recorded.lock().unwrap().push((start, end));
                if start > last_start && end == body.len() - 1 {
                    *split_seen.0.lock().unwrap() = true;
                    split_seen.1.notify_one();
                }
                let slice = &body[start..=end];
                // Explicitly advertise Accept-Ranges: bytes + Content-Length, NO ETag / Last-Modified.
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    slice.len()
                );
                if stream.write_all(header.as_bytes()).is_err() {
                    return;
                }
                // Hold the last scheduled range until a helper requests part of it.
                if start == last_start {
                    let _wait = split_seen
                        .1
                        .wait_timeout_while(
                            split_seen.0.lock().unwrap(),
                            Duration::from_secs(8),
                            |seen| !*seen,
                        )
                        .unwrap();
                }
                let _ = stream.write_all(slice);
            });
        }
    });

    let url = format!("http://{addr}/no-etag.bin");
    let (mut job, dir) = temp_job(&url, false, 0, 2);
    job.etag.clear();
    job.last_modified.clear();
    job.chunk_bytes = total_len as u64;
    let result = run_job(&job);
    done.store(true, Ordering::Release);
    TcpStream::connect(addr).unwrap();
    server.join().unwrap();
    result.unwrap();
    assert!(fs::read(&job.output).unwrap() == body.as_ref());
    let requests = range_requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|&(start, end)| start > last_start && end == total_len - 1),
        "expected dynamic tail-split without ETag, requests={requests:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn curl_low_speed_args_omits_speed_limit_when_throttled() {
    assert_eq!(
        curl_low_speed_args(false),
        &["--speed-time", "30", "--speed-limit", "1024"]
    );
    assert!(curl_low_speed_args(true).is_empty());
}

#[test]
fn waf_curl_cache_hits_expires_and_bounds_capacity() {
    let start = Instant::now();
    let mut cache = WafCurlCache::default();
    assert!(!cache.contains_at("https://cdn.example.test:443", start));

    cache.record_at("https://cdn.example.test:443".into(), start);
    assert!(cache.contains_at(
        "https://cdn.example.test:443",
        start + Duration::from_secs(60)
    ));
    assert!(!cache.contains_at("https://cdn.example.test:443", start + WAF_CURL_CACHE_TTL));
    // Entry was pruned upon expiry.
    assert!(cache.entries.is_empty());

    // Bounded at WAF_CURL_CACHE_MAX_ENTRIES (256), evicting oldest entries.
    for index in 0..(WAF_CURL_CACHE_MAX_ENTRIES + 8) {
        cache.record_at(
            format!("https://host-{index}.example.test:443"),
            start + Duration::from_millis(index as u64),
        );
    }
    assert_eq!(cache.entries.len(), WAF_CURL_CACHE_MAX_ENTRIES);
    assert!(!cache.contains_at(
        "https://host-0.example.test:443",
        start + Duration::from_secs(1)
    ));
    assert!(cache.contains_at(
        &format!(
            "https://host-{}.example.test:443",
            WAF_CURL_CACHE_MAX_ENTRIES + 7
        ),
        start + Duration::from_secs(1)
    ));

    let newest = format!(
        "https://host-{}.example.test:443",
        WAF_CURL_CACHE_MAX_ENTRIES + 7
    );
    cache.invalidate(&newest);
    assert!(!cache.contains_at(&newest, start + Duration::from_secs(1)));
}

#[test]
fn waf_curl_cache_skips_repeat_native_403_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&native_hits);
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            server_hits.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = reader.into_inner().write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let origin_url = format!("http://{addr}/");
    let case_dir = std::env::temp_dir().join(format!(
        "hls-waf-cache-test-{}-{}",
        std::process::id(),
        NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&case_dir).unwrap();
    fs::write(
        case_dir.join("head"),
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n",
    )
    .unwrap();
    fs::write(case_dir.join("body"), b"ok!!").unwrap();

    #[cfg(windows)]
    let script = {
        let path = case_dir.join("fake-curl.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             set \"dir=%~dp0\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" exit /b 1\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               type \"%dir%head\" > \"%~2\"\r\n\
               type \"%dir%body\"\r\n\
               exit /b 0\r\n\
             )\r\n\
             shift /1\r\n\
             goto loop\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = case_dir.join("fake-curl.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             d=\"$(dirname \"$0\")\"\n\
             cat \"$d/head\" > \"$h\"\n\
             cat \"$d/body\"\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((origin_url.clone(), script));

    let url = format!("{origin_url}chunk.bin");
    let origin_key = http_origin(&url).unwrap();
    waf_curl_cache_invalidate(&origin_key);
    let (job, dir) = temp_job(&url, true, 0, 1);

    // First fetch hits native HTTP (gets 403), falls back to curl (200), and caches origin.
    let mut first = fetch(&job, None).unwrap();
    assert_eq!(first.status, 200);
    let mut body1 = Vec::new();
    first.body.read_to_end(&mut body1).unwrap();
    assert_eq!(body1, b"ok!!");
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);
    assert!(waf_curl_cache_hit(&origin_key));

    // Second fetch to the same origin skips native 403 completely and goes straight to curl.
    let mut second = fetch(&job, None).unwrap();
    assert_eq!(second.status, 200);
    let mut body2 = Vec::new();
    second.body.read_to_end(&mut body2).unwrap();
    assert_eq!(body2, b"ok!!");
    assert_eq!(
        native_hits.load(Ordering::SeqCst),
        1,
        "second fetch must skip wasted native 403 round-trip"
    );

    // After cache invalidation, fetch probes native again.
    waf_curl_cache_invalidate(&origin_key);
    let mut third = fetch(&job, None).unwrap();
    assert_eq!(third.status, 200);
    let mut body3 = Vec::new();
    third.body.read_to_end(&mut body3).unwrap();
    assert_eq!(body3, b"ok!!");
    assert_eq!(native_hits.load(Ordering::SeqCst), 2);

    waf_curl_cache_invalidate(&origin_key);
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &origin_url);
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn waf_curl_cache_falls_back_to_native_when_cached_curl_gets_403() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&native_hits);
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let hit = server_hits.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let response = if hit == 0 {
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnat!".as_slice()
            } else {
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .as_slice()
            };
            let _ = reader.into_inner().write_all(response);
        }
    });

    let origin_url = format!("http://{addr}/");
    let case_dir = std::env::temp_dir().join(format!(
        "hls-waf-cache-fallback-test-{}-{}",
        std::process::id(),
        NEXT_TEMP_JOB_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&case_dir).unwrap();
    fs::write(
        case_dir.join("head"),
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
    )
    .unwrap();
    fs::write(case_dir.join("body"), b"").unwrap();
    let curl_log = case_dir.join("curl-hits.txt");

    #[cfg(windows)]
    let script = {
        let path = case_dir.join("fake-curl-403.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             set \"dir=%~dp0\"\r\n\
             echo hit>> \"%dir%curl-hits.txt\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" exit /b 1\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               type \"%dir%head\" > \"%~2\"\r\n\
               exit /b 0\r\n\
             )\r\n\
             shift /1\r\n\
             goto loop\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = case_dir.join("fake-curl-403.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             d=\"$(dirname \"$0\")\"\n\
             echo hit >> \"$d/curl-hits.txt\"\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             cat \"$d/head\" > \"$h\"\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((origin_url.clone(), script));

    let url = format!("{origin_url}seg.ts");
    let origin_key = http_origin(&url).unwrap();
    let (job, dir) = temp_job(&url, true, 0, 1);

    // 1) Cached origin where curl gets 403 must invalidate cache and fall back to native HTTP.
    waf_curl_cache_record(origin_key.clone());
    let mut recovered = fetch(&job, None).unwrap();
    assert_eq!(recovered.status, 200);
    let mut body = Vec::new();
    recovered.body.read_to_end(&mut body).unwrap();
    assert_eq!(body, b"nat!");
    assert!(!waf_curl_cache_hit(&origin_key));
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read_to_string(&curl_log).unwrap().lines().count(),
        1,
        "curl should run once before falling back to native"
    );

    // 2) Cached origin where BOTH curl and native return 403 must not invoke curl twice.
    waf_curl_cache_record(origin_key.clone());
    let denied = fetch(&job, None).unwrap();
    assert_eq!(denied.status, 403);
    assert!(!waf_curl_cache_hit(&origin_key));
    assert_eq!(native_hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        fs::read_to_string(&curl_log).unwrap().lines().count(),
        2,
        "tried_curl guard must prevent invoking curl a second time after native 403"
    );

    waf_curl_cache_invalidate(&origin_key);
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &origin_url);
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn canonical_url_key_strips_signatures_and_keeps_resource_identity() {
    let first = canonical_url_key(
        "HTTPS://UPOS-SZ-MIRRORCOS.BILIVIDEO.COM:443/upgcxcode/12/34/30280.m4s?e=ig8euxZM2rNcNbdlhoNvNC8BqJIzNbfqXBvEqxTEto8BTrNvN0GvT90W5JZMkX_YN0MvXg8gNEV4NC8xNEV4N03eN0B5tZlqNxTEto8BTrNvNeZVuJ10Kj_g2UB02J0mN0B5tZlqNCNEto8BTrNvNC7MTX502C8f2jmMQJ6mqF2fka1mqx6gqj0eN0B599M=&uipk=5&nbs=1&deadline=1700000000&gen=playurlv2&os=cosbv&oi=123&trid=abcd&mid=999&platform=pc&upsig=11111111111111111111111111111111&uparams=e,uipk,nbs,deadline,gen,os,oi,trid,mid,platform#frag",
    );
    let second = canonical_url_key(
        "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/30280.m4s?e=NEW_E&uipk=5&nbs=1&deadline=1999999999&gen=playurlv2&os=cosbv&oi=123&trid=efgh&mid=999&platform=pc&upsig=22222222222222222222222222222222&uparams=e,uipk,nbs,deadline,gen,os,oi,trid,mid,platform",
    );
    assert_eq!(
        first,
        "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/30280.m4s"
    );
    assert_eq!(first, second);
    assert!(!first.contains("upsig="));
    assert!(!first.contains("deadline="));

    let generic_win = canonical_url_key("https://example.com/download?os=win&platform=x64");
    let generic_mac = canonical_url_key("https://example.com/download?os=mac&platform=arm64");
    assert_ne!(generic_win, generic_mac);
    let generic_key_a = canonical_url_key("https://example.com/get?key=fileA");
    let generic_key_b = canonical_url_key("https://example.com/get?key=fileB");
    assert_ne!(generic_key_a, generic_key_b);

    let s3_a = canonical_url_key(
        "https://bucket.s3.amazonaws.com/archive.iso?versionId=7&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA&X-Amz-Date=20260101T000000Z&X-Amz-Expires=900&X-Amz-Signature=deadbeef",
    );
    let s3_b = canonical_url_key(
        "https://bucket.s3.amazonaws.com/archive.iso?versionId=7&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA2&X-Amz-Date=20260102T000000Z&X-Amz-Expires=3600&X-Amz-Signature=cafebabe",
    );
    assert_eq!(
        s3_a,
        "https://bucket.s3.amazonaws.com/archive.iso?versionId=7"
    );
    assert_eq!(s3_a, s3_b);

    let different = canonical_url_key(
        "https://bucket.s3.amazonaws.com/archive.iso?versionId=8&X-Amz-Signature=cafebabe",
    );
    assert_ne!(s3_a, different);
}

#[test]
fn checkpoint_matches_requires_same_session_without_validators_and_rejects_mismatch() {
    let (mut job, dir) = temp_job(
        "https://cdn.example.test/video.mp4?token=new_sig&expires=999999",
        false,
        1024,
        2,
    );
    job.resource_key = canonical_url_key(&job.url);
    job.etag.clear();
    job.last_modified.clear();

    let saved_without_validators = serde_json::json!({
        "version": 2,
        "resource_key": "https://cdn.example.test/video.mp4",
        "etag": "",
        "last_modified": "",
        "session": process_session(),
        "total": 1024,
        "ranges": [[0, 511]]
    });
    assert!(checkpoint_matches(&job, &saved_without_validators));
    let mut unverifiable = saved_without_validators.clone();
    unverifiable.as_object_mut().unwrap().remove("session");
    assert!(!checkpoint_matches(&job, &unverifiable));
    unverifiable["session"] = serde_json::json!("another-process");
    assert!(!checkpoint_matches(&job, &unverifiable));

    // Both checkpoint and probed response have matching strong ETag -> allowed.
    job.etag = "\"same-v1\"".into();
    let saved_v1 = serde_json::json!({
        "version": 2,
        "resource_key": "https://cdn.example.test/video.mp4",
        "etag": "\"same-v1\"",
        "last_modified": "",
        "total": 1024,
        "ranges": [[0, 511]]
    });
    assert!(checkpoint_matches(&job, &saved_v1));

    // Strong ETag changed -> rejected!
    job.etag = "\"changed-v2\"".into();
    assert!(!checkpoint_matches(&job, &saved_v1));

    // Last-Modified changed -> rejected!
    job.etag.clear();
    job.last_modified = "Thu, 22 Oct 2026 10:00:00 GMT".into();
    let saved_mod = serde_json::json!({
        "version": 2,
        "resource_key": "https://cdn.example.test/video.mp4",
        "etag": "",
        "last_modified": "Wed, 21 Oct 2026 10:00:00 GMT",
        "total": 1024,
        "ranges": [[0, 511]]
    });
    assert!(!checkpoint_matches(&job, &saved_mod));

    // A checkpoint cannot omit resource-selecting query parameters, even with the same ETag.
    let (mut keyed_job, keyed_dir) = temp_job(
        "https://example.com/get?b=2&key=fileA&a=1&token=fresh",
        false,
        2048,
        2,
    );
    keyed_job.resource_key = canonical_url_key(&keyed_job.url);
    keyed_job.etag = "\"v1\"".into();
    let saved_without_resource_key = serde_json::json!({
        "version": 2,
        "resource_key": "https://example.com/get?b=2&a=1",
        "etag": "\"v1\"",
        "last_modified": "",
        "total": 2048,
        "ranges": [[0, 1023]]
    });
    assert!(!checkpoint_matches(&keyed_job, &saved_without_resource_key));
    let _ = fs::remove_dir_all(keyed_dir);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn range_worker_outer_stop_checks_control_first_and_interrupts_active_reads() {
    for (control_word, expected_pause) in [("pause", true), ("cancel", false), ("run", false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/65536\r\nContent-Length: 65536\r\n\r\nabcd",
            );
            let _ = ready_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let (mut job, dir) = temp_job(&format!("http://{addr}/video.bin"), false, 65536, 1);
        fs::write(&job.output, []).unwrap();
        let outer_stop = Arc::new(AtomicBool::new(false));
        job.range_stop = Some(Arc::clone(&outer_stop));

        let scheduler = Arc::new(RangeScheduler::new(
            vec![WorkRange {
                start: 0,
                end: 65535,
            }],
            1,
        ));
        let downloaded = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_job = job.clone();
        let worker_failed = Arc::clone(&failed);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            range_worker(
                0,
                &worker_job,
                scheduler,
                downloaded,
                Arc::new(RangeCheckpoints::new(Vec::new())),
                worker_failed,
                worker_stop,
                true,
            )
        });

        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        if control_word != "run" {
            fs::write(&job.control, control_word).unwrap();
        }
        outer_stop.store(true, Ordering::SeqCst);
        let _ = worker.join().unwrap();
        let _ = release_tx.send(());
        let _ = server.join();

        let recorded = failed.lock().unwrap().take();
        let _ = fs::remove_dir_all(dir);
        if expected_pause {
            assert!(
                matches!(recorded, Some(EngineErrorCode::Pause)),
                "expected Pause for control={control_word}, got {recorded:?}"
            );
        } else {
            assert!(
                matches!(recorded, Some(EngineErrorCode::Cancel)),
                "expected Cancel for control={control_word}, got {recorded:?}"
            );
        }
    }
}

#[test]
fn server_capped_206_partial_content_does_not_halve_desired_workers() {
    let body: &'static [u8] = Box::leak(
        (0..512 * 1024)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peak_inflight = Arc::new(AtomicUsize::new(0));
    let active_inflight = Arc::new(AtomicUsize::new(0));
    let peak_srv = Arc::clone(&peak_inflight);
    let active_srv = Arc::clone(&active_inflight);
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let peak = Arc::clone(&peak_srv);
            let active = Arc::clone(&active_srv);
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req = String::new();
                let mut range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("range:") {
                        range_hdr = Some(line.split_once(':').unwrap().1.trim().to_string());
                    }
                    req.push_str(&line);
                }
                if req.is_empty() {
                    return;
                }
                let mut out = reader.into_inner();
                if let Some(spec) = range_hdr.and_then(|r| {
                    r.strip_prefix("bytes=")
                        .and_then(|s| s.split_once('-'))
                        .and_then(|(a, b)| {
                            Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                        })
                }) {
                    let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = peak.fetch_max(now_active, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(25));
                    let start = spec.0.min(body.len() - 1);
                    // Cap each 206 response window to at most 64 KiB regardless of requested end.
                    let capped_end = spec.1.min(start + 64 * 1024 - 1).min(body.len() - 1);
                    let slice = &body[start..=capped_end];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: \"capped\"\r\nContent-Range: bytes {start}-{capped_end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        slice.len()
                    );
                    let _ = out.write_all(header.as_bytes());
                    let _ = out.write_all(slice);
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
    });
    let url = format!("http://{addr}/capped.bin");
    let (mut job, dir) = temp_job(&url, false, body.len() as u64, 4);
    job.etag = "\"capped\"".into();
    job.chunk_bytes = 256 * 1024;
    run_job(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    let observed_peak = peak_inflight.load(Ordering::SeqCst);
    // Verify multi-worker splitting stayed active (>= 2 concurrent workers) and was not crushed to 1 by congestion penalties.
    assert!(
        observed_peak >= 2,
        "expected concurrent multi-range workers without congestion collapse, peak_inflight={observed_peak}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn fetch_browser_first_does_not_retry_across_transports_on_terminal_404() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&native_hits);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut scratch = [0u8; 512];
            let _ = stream.read(&mut scratch);
            server_hits.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let case_dir = std::env::temp_dir().join(format!("hls-browser-first-404-{stamp}"));
    fs::create_dir_all(&case_dir).unwrap();
    let curl_log = case_dir.join("curl-hits.txt");
    fs::write(&curl_log, "").unwrap();
    fs::write(
        case_dir.join("head"),
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
    )
    .unwrap();

    #[cfg(windows)]
    let script = {
        let path = case_dir.join("fake-curl.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             setlocal\r\n\
             set \"D=%~dp0\"\r\n\
             echo hit>>\"%D%curl-hits.txt\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" goto done\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               copy /y \"%D%head\" \"%~2\" >nul\r\n\
               goto done\r\n\
             )\r\n\
             shift\r\n\
             goto loop\r\n\
             :done\r\n\
             exit /b 0\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = case_dir.join("fake-curl.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             d=\"$(dirname \"$0\")\"\n\
             echo hit >> \"$d/curl-hits.txt\"\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             cat \"$d/head\" > \"$h\"\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    let http_origin_url = format!("http://127.0.0.1:{}/", addr.port());
    let https_origin_url = format!("https://127.0.0.1:{}/", addr.port());
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((http_origin_url.clone(), script.clone()));
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((https_origin_url.clone(), script));

    // 1. Uncached origin: native transport runs first, receives terminal 404,
    //    and must NOT spawn curl-impersonate.
    let uncached_url = format!("{http_origin_url}missing.m4s");
    let (mut uncached_job, dir1) = temp_job(&uncached_url, true, 0, 1);
    uncached_job.method = "GET".into();
    let fetched = fetch_browser_first(&uncached_job, None).unwrap();
    assert_eq!(fetched.status, 404);
    assert_eq!(
        native_hits.load(Ordering::SeqCst),
        1,
        "uncached segment fetch must try fast in-process native HTTP first"
    );
    assert_eq!(
        fs::read_to_string(&curl_log).unwrap().lines().count(),
        0,
        "terminal 404 from primary native transport must not fall back to curl"
    );

    // 2. WAF-cached origin: curl runs first, receives terminal 404,
    //    and must NOT fall back to native HTTP.
    let https_origin_key = http_origin(&https_origin_url).unwrap();
    waf_curl_cache_record(https_origin_key.clone());
    let cached_url = format!("{https_origin_url}missing.m4s");
    let (mut cached_job, dir2) = temp_job(&cached_url, true, 0, 1);
    cached_job.method = "GET".into();
    let fetched_cached = fetch_browser_first(&cached_job, None).unwrap();
    assert_eq!(fetched_cached.status, 404);
    assert_eq!(
        fs::read_to_string(&curl_log).unwrap().lines().count(),
        1,
        "WAF-cached origin must execute curl once on terminal 404"
    );
    assert_eq!(
        native_hits.load(Ordering::SeqCst),
        1,
        "terminal 404 from WAF-cached curl must not fall back to native HTTP"
    );
    waf_curl_cache_invalidate(&https_origin_key);

    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &http_origin_url && item != &https_origin_url);
    let _ = fs::remove_dir_all(dir1);
    let _ = fs::remove_dir_all(dir2);
    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn fetch_browser_first_prefers_native_and_caches_waf_curl_fallback() {
    let mode = Arc::new(AtomicUsize::new(200));
    let server_mode = Arc::clone(&mode);
    let native_hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&native_hits);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
            let Some(request_line) = lines.next() else {
                continue;
            };
            if request_line.is_empty() || !lines.any(|line| line.is_empty()) {
                continue;
            }
            eprintln!("native test server received {request_line}");
            server_hits.fetch_add(1, Ordering::SeqCst);
            match server_mode.load(Ordering::SeqCst) {
                200 => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nnative",
                    );
                }
                code => {
                    let reply = format!(
                        "HTTP/1.1 {code} Challenge\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(reply.as_bytes());
                }
            }
        }
    });

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let case_dir = std::env::temp_dir().join(format!("hls-browser-first-waf-{stamp}"));
    fs::create_dir_all(&case_dir).unwrap();
    let curl_log = case_dir.join("curl-hits.txt");
    fs::write(&curl_log, "").unwrap();
    fs::write(
        case_dir.join("head"),
        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n",
    )
    .unwrap();

    #[cfg(windows)]
    let script = {
        let path = case_dir.join("fake-curl.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             setlocal\r\n\
             set \"D=%~dp0\"\r\n\
             echo hit>>\"%D%curl-hits.txt\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" goto out\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               copy /y \"%D%head\" \"%~2\" >nul\r\n\
             )\r\n\
             shift\r\n\
             goto loop\r\n\
             :out\r\n\
             <nul set /p =curl\r\n\
             exit /b 0\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = case_dir.join("fake-curl.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             d=\"$(dirname \"$0\")\"\n\
             echo hit >> \"$d/curl-hits.txt\"\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             cat \"$d/head\" > \"$h\"\n\
             printf 'curl'\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    let origin_url = format!("http://127.0.0.1:{}/", addr.port());
    let origin_key = http_origin(&origin_url).unwrap();
    waf_curl_cache_invalidate(&origin_key);
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((origin_url.clone(), script));

    // A TCP connection closed without sending an HTTP request is not a native hit.
    drop(TcpStream::connect(addr).unwrap());

    // Normal 200 OK segment: zero curl processes spawned!
    let seg1 = format!("{origin_url}seg1.ts");
    let (status, body, _) =
        fetch_bytes_with_transport(&seg1, &HashMap::new(), "", true, Some(1024)).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, b"native");
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read_to_string(&curl_log).unwrap().lines().count(), 0);

    // WAF 429/503/403 challenge: native hits 503, falls back to curl, caches origin!
    mode.store(503, Ordering::SeqCst);
    let seg2 = format!("{origin_url}seg2.ts");
    let (status, body, _) =
        fetch_bytes_with_transport(&seg2, &HashMap::new(), "", true, Some(1024)).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, b"curl");
    assert_eq!(native_hits.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read_to_string(&curl_log).unwrap().lines().count(), 1);
    assert!(waf_curl_cache_hit(&origin_key));

    // Next segment on the WAF-flagged origin goes straight to curl with 0 native hits!
    let seg3 = format!("{origin_url}seg3.ts");
    let (status, body, _) =
        fetch_bytes_with_transport(&seg3, &HashMap::new(), "", true, Some(1024)).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, b"curl");
    assert_eq!(native_hits.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read_to_string(&curl_log).unwrap().lines().count(), 2);

    waf_curl_cache_invalidate(&origin_key);
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &origin_url);
    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn primary_rotated_identity_updates_mirrors_and_pause_cancel_short_circuits() {
    let fresh_payload: &'static [u8] = b"0123456789abcdef";
    let stale_payload: &'static [u8] = b"0123456789";

    // 1) Primary probes with rotated size/ETag (preset job had stale total=10 or stale etag),
    //    must NOT self-reject with "mirror identity mismatch", and updates mirror identity.
    let primary_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let primary_url = format!("http://{}/item.bin", primary_listener.local_addr().unwrap());
    thread::spawn(move || {
        let mut probe_only = true;
        while let Ok((stream, _)) = primary_listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range_hdr = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(rest) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range_hdr = rest.trim().to_string();
                }
            }
            let mut out = reader.into_inner();
            if range_hdr == "bytes=0-0" {
                let _ = write!(
                    out,
                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: \"live-v2\"\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n0",
                    fresh_payload.len()
                );
            } else if probe_only {
                // Fail primary's range transfer so mirrors are tested against primary's live probe identity!
                probe_only = false;
                let _ = out.write_all(
                    b"HTTP/1.1 503 Unavailable\r\nRetry-After: 999\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                let _ = write!(
                    out,
                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: \"live-v2\"\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    fresh_payload.len() - 1,
                    fresh_payload.len(),
                    fresh_payload.len()
                );
                let _ = out.write_all(fresh_payload);
            }
        }
    });

    let serve_etag_body = |body: &'static [u8], etag: &'static str| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mirror.bin", listener.local_addr().unwrap());
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut range_hdr = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(rest) = line.to_ascii_lowercase().strip_prefix("range:") {
                        range_hdr = rest.trim().to_string();
                    }
                }
                let mut out = reader.into_inner();
                if range_hdr == "bytes=0-0" {
                    let _ = write!(
                        out,
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = out.write_all(&body[..1]);
                } else {
                    let _ = write!(
                        out,
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len() - 1,
                        body.len(),
                        body.len()
                    );
                    let _ = out.write_all(body);
                }
            }
        });
        url
    };

    let stale_mirror = serve_etag_body(stale_payload, "\"stale-v1\"");
    let matching_mirror = serve_etag_body(fresh_payload, "\"live-v2\"");

    // Preset stale job.total = 10, empty etag: primary probes 16 + "live-v2", fails transfer (503),
    // skips stale_mirror (10 + "stale-v1"), and succeeds on matching_mirror (16 + "live-v2")!
    let (mut job1, dir1) = temp_job(&primary_url, false, stale_payload.len() as u64, 1);
    job1.etag.clear();
    job1.mirrors = vec![stale_mirror, matching_mirror];
    let report1 = run_job_report(&job1).unwrap();
    assert_eq!(fs::read(&job1.output).unwrap(), fresh_payload);
    assert_eq!(report1.mirrors[0].state, "skipped");
    assert_eq!(report1.mirrors[1].state, "active");
    let _ = fs::remove_dir_all(dir1);

    // Next run on primary directly with preset stale etag and total=0 succeeds directly on primary!
    let (mut job2, dir2) = temp_job(&primary_url, false, 0, 1);
    job2.etag = "\"stale-v1\"".into();
    let report2 = run_job_report(&job2).unwrap();
    assert_eq!(report2.used_url, primary_url);
    assert_eq!(fs::read(&job2.output).unwrap(), fresh_payload);
    let _ = fs::remove_dir_all(dir2);

    // 2) Pause/Cancel on primary must short-circuit immediately without probing mirrors.
    for (word, is_pause) in [("pause", true), ("cancel", false)] {
        let mirror_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&mirror_hits);
        let mirror_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mirror_url = format!("http://{}/m.bin", mirror_listener.local_addr().unwrap());
        thread::spawn(move || {
            if mirror_listener.accept().is_ok() {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (mut stop_job, stop_dir) = temp_job(&primary_url, false, 0, 1);
        stop_job.etag.clear();
        stop_job.mirrors = vec![mirror_url];
        fs::write(&stop_job.control, word).unwrap();
        let err = run_job_report(&stop_job).unwrap_err();
        if is_pause {
            assert!(matches!(err, EngineError::Pause), "{err:?}");
        } else {
            assert!(matches!(err, EngineError::Cancel), "{err:?}");
        }
        assert_eq!(
            mirror_hits.load(Ordering::SeqCst),
            0,
            "{word} must not fall through to remaining mirrors"
        );
        let _ = fs::remove_dir_all(stop_dir);
    }
}

#[test]
fn waf_curl_cache_retains_transient_statuses_and_preserves_403_on_curl_transport_failure() {
    for s in [200, 206, 302, 401, 404, 410, 429, 451, 500, 502, 503, 504] {
        assert!(
            curl_cached_direct_status(s),
            "status {s} should return directly"
        );
    }
    assert!(!curl_cached_direct_status(403));
    assert!(!curl_cached_evict_status(429));
    assert!(!curl_cached_evict_status(503));
    assert!(curl_cached_evict_status(404));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let native_hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&native_hits);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            server_hits.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let case_dir = std::env::temp_dir().join(format!("hls-waf-parity-{stamp}"));
    fs::create_dir_all(&case_dir).unwrap();

    #[cfg(windows)]
    let script = {
        let path = case_dir.join("fake-curl.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             setlocal\r\n\
             set \"D=%~dp0\"\r\n\
             if exist \"%D%fail\" exit /b 7\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" exit /b 0\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               type \"%D%head\" >> \"%~2\"\r\n\
               exit /b 0\r\n\
             )\r\n\
             shift\r\n\
             goto loop\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = case_dir.join("fake-curl.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             d=\"$(dirname \"$0\")\"\n\
             [ -f \"$d/fail\" ] && exit 7\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             cat \"$d/head\" > \"$h\"\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    let origin_url = format!("http://127.0.0.1:{}/", addr.port());
    let origin_key = http_origin(&origin_url).unwrap();
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((origin_url.clone(), script));
    let url = format!("{origin_url}asset.bin");
    let (job, dir) = temp_job(&url, true, 0, 1);

    // 1) Transient 429 and 503 on cached curl must NOT evict waf_curl_cache or hit native HTTP.
    for code in [429u16, 503u16] {
        fs::write(
            case_dir.join("head"),
            format!("HTTP/1.1 {code} Busy\r\nContent-Length: 0\r\n\r\n"),
        )
        .unwrap();
        waf_curl_cache_record(origin_key.clone());
        assert_eq!(fetch(&job, None).unwrap().status, code);
        assert!(
            waf_curl_cache_hit(&origin_key),
            "fetch must keep waf_curl_cache on transient {code}"
        );
        assert_eq!(fetch_browser_first(&job, None).unwrap().status, code);
        assert!(
            waf_curl_cache_hit(&origin_key),
            "fetch_browser_first must keep waf_curl_cache on transient {code}"
        );
        assert_eq!(native_hits.load(Ordering::SeqCst), 0);
    }

    // 2) Uncached native 403 + curl transport/spawn failure must return Ok(first) with status 403!
    waf_curl_cache_invalidate(&origin_key);
    fs::write(case_dir.join("fail"), b"1").unwrap();
    let fallback_403 = fetch(&job, None).unwrap();
    assert_eq!(fallback_403.status, 403);
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);

    waf_curl_cache_invalidate(&origin_key);
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &origin_url);
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn fetch_range_checkpoints_verified_prefix_on_chunked_tail_truncation_and_scheduler_idle_is_atomic()
{
    // 1) Chunked 206 delivers first chunk (4 bytes) cleanly, then truncates terminator on final chunk.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/chunked.bin", listener.local_addr().unwrap());
    let first_attempt = Arc::new(AtomicBool::new(true));
    let first_srv = Arc::clone(&first_attempt);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            if first_srv.swap(false, Ordering::SeqCst) {
                let _ = stream.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nETag: \"native-test\"\r\nContent-Range: bytes 0-7/8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n4\r\nefgh",
                );
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });
    let (job, dir) = temp_job(&url, false, 8, 1);
    assert!(run_job(&job).is_err());
    assert_eq!(
        load_completed_ranges(&job),
        Some(vec![(0, 3)]),
        "verified chunk [0..=3] must be durably checkpointed before returning truncation error"
    );
    assert_eq!(&fs::read(&job.output).unwrap()[..4], b"abcd");
    let _ = fs::remove_dir_all(dir);

    // 2) RangeScheduler::is_idle never observes a false-idle gap during pending->active transitions.
    let ranges: Vec<WorkRange> = (0..64)
        .map(|i| WorkRange {
            start: i * 1024,
            end: (i + 1) * 1024 - 1,
        })
        .collect();
    let scheduler = Arc::new(RangeScheduler::new(ranges, 8));
    let remaining = Arc::new(AtomicUsize::new(64));
    std::thread::scope(|scope| {
        let sched_obs = Arc::clone(&scheduler);
        let rem_obs = Arc::clone(&remaining);
        scope.spawn(move || {
            while rem_obs.load(Ordering::Acquire) > 0 {
                if sched_obs.is_idle() {
                    assert_eq!(
                        rem_obs.load(Ordering::Acquire),
                        0,
                        "RangeScheduler::is_idle() returned true while ranges were still pending/active"
                    );
                }
                std::hint::spin_loop();
            }
        });
        for worker in 0..4 {
            let sched_w = Arc::clone(&scheduler);
            let rem_w = Arc::clone(&remaining);
            scope.spawn(move || {
                while let Some(claimed) = sched_w.claim(worker) {
                    sched_w.note_success();
                    rem_w.fetch_sub(1, Ordering::Release);
                    sched_w.complete(claimed.id);
                }
            });
        }
    });
    assert!(scheduler.is_idle());
}

#[test]
fn create_curl_temp_dir_produces_distinct_atomic_directories() {
    let created: Vec<PathBuf> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16)
            .map(|_| scope.spawn(|| create_curl_temp_dir().unwrap()))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let unique: std::collections::HashSet<&PathBuf> = created.iter().collect();
    assert_eq!(unique.len(), 16);
    for path in &created {
        assert!(path.is_dir());
        let _ = fs::remove_dir_all(path);
    }
}

#[test]
fn read_metadata_normalizes_head_preserves_non_200_status_and_rejects_compressed_ranges() {
    // 1) Case-insensitive HEAD (" head ") sends HEAD and ignores large Content-Length when limit=0.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/doc.html", listener.local_addr().unwrap());
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
        }
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        first
    });
    let head_spec = crate::TaskSpec {
        url,
        request_method: " head ".into(),
        ..Default::default()
    };
    let head_meta = read_metadata(&head_spec, None, 0, None).unwrap();
    assert_eq!(head_meta.status, 200);
    assert!(head_meta.body.is_empty());
    assert_eq!(head_meta.content_length, Some(999999));
    assert!(srv.join().unwrap().starts_with("HEAD /doc.html HTTP/1.1"));

    // 2) Non-200 GET statuses (404, 500) return Ok with empty body even if error body exceeds limit!
    for code in [404u16, 500u16] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/err", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 {code} Error\r\nContent-Length: 512\r\nConnection: close\r\n\r\n{}",
                "x".repeat(512)
            );
        });
        let spec = crate::TaskSpec {
            url,
            request_method: "GET".into(),
            ..Default::default()
        };
        let res = read_metadata(&spec, None, 4, None).unwrap();
        assert_eq!(res.status, code);
        assert!(res.body.is_empty());
    }

    // 3) Range 206 with compressed Content-Encoding is rejected fail-closed!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/archive.zip", listener.local_addr().unwrap());
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/100\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\nConnection: close\r\n\r\n\x1f\x8b\x08\x00",
        );
    });
    let zip_spec = crate::TaskSpec {
        url,
        request_method: "GET".into(),
        ..Default::default()
    };
    let err = read_metadata(&zip_spec, Some("bytes=0-3"), 16, None)
        .err()
        .expect("expected compressed Content-Encoding error");
    assert!(err.contains("compressed Content-Encoding"), "{err}");
}

#[test]
fn invalid_manual_proxy_fails_closed_without_opening_direct_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let url = format!("http://{}/secret.bin", listener.local_addr().unwrap());
    thread::spawn(move || {
        if listener.accept().is_ok() {
            hits_srv.fetch_add(1, Ordering::SeqCst);
        }
    });
    let (mut job, dir) = temp_job(&url, true, 0, 1);
    job.proxy = crate::net_policy::INVALID_MANUAL_PROXY.into();
    let err = run_job(&job).unwrap_err();
    assert!(
        err.to_string().contains("手动代理模式未配置代理服务器地址"),
        "{err}"
    );
    let spec = crate::TaskSpec {
        url,
        proxy: crate::net_policy::INVALID_MANUAL_PROXY.into(),
        ..Default::default()
    };
    let meta_err = read_metadata(&spec, None, 64, None)
        .err()
        .expect("expected fail-closed proxy error");
    assert!(
        meta_err.contains("手动代理模式未配置代理服务器地址"),
        "{meta_err}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let _ = fs::remove_dir_all(dir);
}

fn with_test_dns_override<T>(host: &str, ips: Vec<IpAddr>, work: impl FnOnce() -> T) -> T {
    let key = host.trim_end_matches('.').to_ascii_lowercase();
    let store = TEST_DNS_OVERRIDES.get_or_init(|| Mutex::new(HashMap::new()));
    store
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key.clone(), ips);
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(store) = TEST_DNS_OVERRIDES.get() {
                store
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&self.0);
            }
        }
    }
    let _guard = Guard(key);
    work()
}

fn with_test_system_proxy_override<T>(
    prefix: &str,
    result: Result<Option<String>, String>,
    work: impl FnOnce() -> T,
) -> T {
    let prefix = prefix.to_string();
    let store = TEST_SYSTEM_PROXY_OVERRIDES.get_or_init(|| Mutex::new(Vec::new()));
    store
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((prefix.clone(), result));
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(store) = TEST_SYSTEM_PROXY_OVERRIDES.get() {
                store
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .retain(|(item, _)| item != &self.0);
            }
        }
    }
    let _guard = Guard(prefix);
    work()
}

#[test]
fn system_proxy_direct_enforces_ssrf_blocking_ip_pinning_and_lan_dns_scope() {
    use std::net::Ipv4Addr;

    // 1) LAN hostname resolving exclusively to RFC1918 under system->DIRECT is classified as LocalDns,
    //    pins its private IP, strips rebound public IPs, and blocks redirects to other private hosts.
    with_test_system_proxy_override("http://g21-lan.corp.test/", Ok(None), || {
        with_test_dns_override(
            "g21-lan.corp.test",
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))],
            || {
                let scope = entry_network_scope(
                    "http://g21-lan.corp.test/share/video.mp4",
                    crate::net_policy::SYSTEM_PROXY_SENTINEL,
                );
                assert!(matches!(
                    &scope,
                    NetworkScope::LocalDns(host) if host == "g21-lan.corp.test"
                ));
                let parsed = parse_http_url("http://g21-lan.corp.test/share/video.mp4").unwrap();
                let pinned = scope
                    .destination(&parsed, crate::net_policy::SYSTEM_PROXY_SENTINEL)
                    .unwrap();
                assert_eq!(
                    pinned,
                    vec![SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
                        80
                    )]
                );

                // Other private targets (e.g. cloud metadata) remain blocked even from LocalDns.
                let meta_parsed =
                    parse_http_url("http://169.254.169.254/latest/meta-data").unwrap();
                let meta_err = scope
                    .destination_for_url(
                        "http://169.254.169.254/latest/meta-data",
                        &meta_parsed,
                        crate::net_policy::SYSTEM_PROXY_SENTINEL,
                        || Ok(()),
                    )
                    .unwrap_err();
                assert!(
                    meta_err.to_string().contains("private network"),
                    "{meta_err}"
                );
            },
        );
    });

    // 2) When system proxy resolves an upstream proxy, unresolvable `.test` hosts do NOT fail local DNS.
    with_test_system_proxy_override(
        "http://g21-proxied-only.test/",
        Ok(Some("http://127.0.0.1:8888".into())),
        || {
            let scope = entry_network_scope(
                "http://g21-proxied-only.test/video.mp4",
                crate::net_policy::SYSTEM_PROXY_SENTINEL,
            );
            assert!(matches!(scope, NetworkScope::Public));
            let parsed = parse_http_url("http://g21-proxied-only.test/video.mp4").unwrap();
            let pinned = scope
                .destination_for_url(
                    "http://g21-proxied-only.test/video.mp4",
                    &parsed,
                    crate::net_policy::SYSTEM_PROXY_SENTINEL,
                    || Ok(()),
                )
                .unwrap();
            assert!(pinned.is_empty());
        },
    );

    // 3) Under system->DIRECT on a Public entry, DNS rebinding to loopback / link-local / RFC1918 is blocked,
    //    and mixed DNS strips private answers while pinning public IPs via `--resolve` in curl.
    with_test_system_proxy_override("http://g21-rebind.cdn.test", Ok(None), || {
        with_test_dns_override(
            "g21-rebind.cdn.test",
            vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            ],
            || {
                let parsed = parse_http_url("http://g21-rebind.cdn.test/secret").unwrap();
                let err = NetworkScope::Public
                    .destination_for_url(
                        "http://g21-rebind.cdn.test/secret",
                        &parsed,
                        crate::net_policy::SYSTEM_PROXY_SENTINEL,
                        || Ok(()),
                    )
                    .unwrap_err();
                assert!(
                    err.to_string()
                        .contains("DNS returned no address in the permitted network"),
                    "{err}"
                );
            },
        );
    });

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let case_dir = std::env::temp_dir().join(format!("hls-g21-curl-{stamp}"));
    fs::create_dir_all(&case_dir).unwrap();
    fs::write(
        case_dir.join("head"),
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n",
    )
    .unwrap();
    #[cfg(windows)]
    let script = {
        let path = case_dir.join("fake-curl.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             setlocal\r\n\
             set \"D=%~dp0\"\r\n\
             echo %*>> \"%D%args.txt\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" exit /b 0\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               type \"%D%head\" >> \"%~2\"\r\n\
               <nul set /p =ok\r\n\
               exit /b 0\r\n\
             )\r\n\
             shift\r\n\
             goto loop\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = case_dir.join("fake-curl.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             d=\"$(dirname \"$0\")\"\n\
             printf '%s\\n' \"$*\" >> \"$d/args.txt\"\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             cat \"$d/head\" > \"$h\"\n\
             printf 'ok'\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    let mixed_origin = "http://g21-mixed.cdn.test:8080/".to_string();
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((mixed_origin.clone(), script));

    #[cfg(windows)]
    with_test_system_proxy_override("http://g21-mixed.cdn.test:8080/", Ok(None), || {
        with_test_dns_override(
            "g21-mixed.cdn.test",
            vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            ],
            || {
                let url = format!("{mixed_origin}video.mp4");
                let (mut job, dir) = temp_job(&url, true, 0, 1);
                job.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into();
                let mut res = fetch_curl_follow(&job, None).unwrap().unwrap();
                let mut out = Vec::new();
                res.body.read_to_end(&mut out).unwrap();
                assert_eq!(out, b"ok");
                // cmd.exe writes paths in its local code page. Only the ASCII flags matter here.
                let raw_args = fs::read(case_dir.join("args.txt")).unwrap();
                let args = String::from_utf8_lossy(&raw_args);
                assert!(
                    args.contains("--resolve *:8080:93.184.216.34") && !args.contains("127.0.0.1"),
                    "curl must pin only public IP and strip loopback: {args}"
                );
                assert!(args.contains("--noproxy *"), "{args}");

                // Redirect from public origin to 127.0.0.1 under system->DIRECT must fail closed!
                fs::write(
                    case_dir.join("head"),
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/admin\r\nContent-Length: 0\r\n\r\n",
                )
                .unwrap();
                let redirect_err = fetch_curl_follow(&job, None)
                    .unwrap()
                    .err()
                    .expect("expected SSRF block on redirect");
                assert!(
                    redirect_err.to_string().contains("private network"),
                    "{redirect_err}"
                );
                let _ = fs::remove_dir_all(dir);
            },
        );
    });

    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &mixed_origin);
    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn redirect_loops_enforce_allowed_hosts_across_native_and_curl_transports() {
    let forbidden_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let forbidden_port = forbidden_listener.local_addr().unwrap().port();
    let forbidden_hits = Arc::new(AtomicUsize::new(0));
    let forbidden_hits_srv = Arc::clone(&forbidden_hits);
    thread::spawn(move || {
        while forbidden_listener.accept().is_ok() {
            forbidden_hits_srv.fetch_add(1, Ordering::SeqCst);
        }
    });

    let allowed_target = serve_body(b"whitelisted-ok");
    let allowed_target_port = parse_http_url(&allowed_target).unwrap().port;

    let status_code = Arc::new(AtomicUsize::new(302));
    let redirect_to = Arc::new(Mutex::new(format!(
        "http://127.0.0.1:{forbidden_port}/secret.bin"
    )));
    let redirect_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let entry_port = redirect_listener.local_addr().unwrap().port();
    let status_srv = Arc::clone(&status_code);
    let loc_srv = Arc::clone(&redirect_to);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = redirect_listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let code = status_srv.load(Ordering::SeqCst);
            let location = loc_srv.lock().unwrap().clone();
            let _ = write!(
                stream,
                "HTTP/1.1 {code} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });

    let entry_url = format!("http://127.0.0.1:{entry_port}/start");
    let allow_list = format!("127.0.0.1:{entry_port}, 127.0.0.1:{allowed_target_port}");

    crate::net_policy::with_allowed_hosts(&allow_list, || {
        for code in [301usize, 302, 303, 307, 308] {
            status_code.store(code, Ordering::SeqCst);
            *redirect_to.lock().unwrap() = format!("http://127.0.0.1:{forbidden_port}/secret.bin");
            let (mut job, dir) = temp_job(&entry_url, true, 0, 1);
            let err = fetch_follow(&job, None)
                .err()
                .expect("native redirect to non-whitelisted host must fail");
            assert!(
                err.to_string().contains("允许的域名范围"),
                "status {code}: {err}"
            );
            #[cfg(windows)]
            {
                job.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into();
                let win_err = fetch_follow(&job, None)
                    .err()
                    .expect("WinHTTP redirect to non-whitelisted host must fail");
                assert!(
                    win_err.to_string().contains("允许的域名范围"),
                    "WinHTTP status {code}: {win_err}"
                );
            }
            let _ = fs::remove_dir_all(dir);
        }

        // Redirect to a second whitelisted origin succeeds.
        status_code.store(302, Ordering::SeqCst);
        *redirect_to.lock().unwrap() = allowed_target.clone();
        let (job, dir) = temp_job(&entry_url, true, 0, 1);
        let mut ok = fetch_follow(&job, None).unwrap();
        let mut bytes = Vec::new();
        ok.body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"whitelisted-ok");
        let _ = fs::remove_dir_all(dir);
    });
    assert_eq!(forbidden_hits.load(Ordering::SeqCst), 0);

    // Also verify curl-impersonate redirect loop blocks non-whitelisted Location before connecting.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let curl_dir = std::env::temp_dir().join(format!("hls-g22-curl-{stamp}"));
    fs::create_dir_all(&curl_dir).unwrap();
    fs::write(
        curl_dir.join("head"),
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{forbidden_port}/secret.bin\r\nContent-Length: 0\r\n\r\n"
        ),
    )
    .unwrap();
    #[cfg(windows)]
    let script = {
        let path = curl_dir.join("fake-curl.cmd");
        fs::write(
            &path,
            "@echo off\r\n\
             setlocal\r\n\
             set \"D=%~dp0\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" exit /b 0\r\n\
             if \"%~1\"==\"--dump-header\" (\r\n\
               type \"%D%head\" >> \"%~2\"\r\n\
               exit /b 0\r\n\
             )\r\n\
             shift\r\n\
             goto loop\r\n",
        )
        .unwrap();
        path
    };
    #[cfg(not(windows))]
    let script = {
        use std::os::unix::fs::PermissionsExt;
        let path = curl_dir.join("fake-curl.sh");
        fs::write(
            &path,
            "#!/bin/sh\n\
             d=\"$(dirname \"$0\")\"\n\
             h=; p=\n\
             for a in \"$@\"; do [ \"$p\" = \"--dump-header\" ] && h=\"$a\"; p=\"$a\"; done\n\
             cat \"$d/head\" > \"$h\"\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let curl_origin = format!("http://127.0.0.1:{entry_port}/");
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((curl_origin.clone(), script));
    crate::net_policy::with_allowed_hosts(&allow_list, || {
        let (job, dir) = temp_job(&entry_url, true, 0, 1);
        let err = fetch_curl_follow(&job, None)
            .unwrap()
            .err()
            .expect("curl redirect to non-whitelisted host must fail");
        assert!(err.to_string().contains("允许的域名范围"), "{err}");
        let _ = fs::remove_dir_all(dir);
    });
    assert_eq!(forbidden_hits.load(Ordering::SeqCst), 0);
    TEST_CURL_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|(item, _)| item != &curl_origin);
    let _ = fs::remove_dir_all(curl_dir);
}

#[cfg(windows)]
#[test]
fn redirects_and_mirrors_reevaluate_proxy_bypass_in_both_directions() {
    // Bypassed internal server (must NEVER be reached through the HTTP proxy).
    let internal_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let internal_port = internal_listener.local_addr().unwrap().port();
    let internal_hits = Arc::new(AtomicUsize::new(0));
    let internal_hits_srv = Arc::clone(&internal_hits);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = internal_listener.accept() {
            internal_hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            if req_line.contains("/to-external") {
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: http://g23-external.proxy.test/final.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            } else if req_line.contains("/fail") {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\ninternal-ok",
                );
            }
        }
    });

    // HTTP proxy server: serves `g23-external.proxy.test` (unresolvable directly!) and rejects internal_port.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
    let proxy_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let proxy_seen_srv = Arc::clone(&proxy_seen);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = proxy_listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let target = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            proxy_seen_srv.lock().unwrap().push(target.clone());
            if target.contains(&format!("127.0.0.1:{internal_port}")) {
                let _ = stream.write_all(
                    b"HTTP/1.1 502 LeakedBypassedToProxy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else if target.contains("/to-internal") {
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{internal_port}/direct.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            } else if target.contains("/fail") {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nexternal-ok",
                );
            }
        }
    });

    let bypass = format!("127.0.0.1:{internal_port}");

    crate::net_policy::with_proxy_policy("manual", &proxy_url, &bypass, "", || {
        // 1) External (proxied) -> Bypassed internal (direct) redirect.
        let ext_start = "http://g23-external.proxy.test/to-internal";
        let (mut job_a, dir_a) = temp_job(ext_start, true, 0, 1);
        job_a.proxy = proxy_url.clone();
        // Override scope to Local so test loopback redirect is permitted while testing proxy_bypass routing.
        let _scope = set_media_network_scope(Some(NetworkScope::Local));
        run_job(&job_a).unwrap();
        assert_eq!(fs::read(&job_a.output).unwrap(), b"internal-ok");
        drop(_scope);
        let _ = fs::remove_dir_all(dir_a);

        // 2) Bypassed internal (direct) -> External (proxied) redirect.
        let int_start = format!("http://127.0.0.1:{internal_port}/to-external");
        let (mut job_b, dir_b) = temp_job(&int_start, true, 0, 1);
        job_b.proxy = crate::net_policy::DIRECT_PROXY_SENTINEL.into();
        run_job(&job_b).unwrap();
        assert_eq!(fs::read(&job_b.output).unwrap(), b"external-ok");
        let _ = fs::remove_dir_all(dir_b);

        // 3) Mirror failover: bypassed internal primary fails -> external mirror uses proxy.
        let int_fail = format!("http://127.0.0.1:{internal_port}/fail");
        let (mut job_c, dir_c) = temp_job(&int_fail, true, 0, 1);
        job_c.proxy = crate::net_policy::DIRECT_PROXY_SENTINEL.into();
        job_c.mirrors = vec!["http://g23-external.proxy.test/mirror.bin".into()];
        run_job(&job_c).unwrap();
        assert_eq!(fs::read(&job_c.output).unwrap(), b"external-ok");
        let _ = fs::remove_dir_all(dir_c);

        // 4) Mirror failover: external primary fails -> bypassed internal mirror connects direct.
        let ext_fail = "http://g23-external.proxy.test/fail";
        let (mut job_d, dir_d) = temp_job(ext_fail, true, 0, 1);
        job_d.proxy = proxy_url.clone();
        job_d.mirrors = vec![format!("http://127.0.0.1:{internal_port}/mirror.bin")];
        let _scope_d = set_media_network_scope(Some(NetworkScope::Local));
        run_job(&job_d).unwrap();
        assert_eq!(fs::read(&job_d.output).unwrap(), b"internal-ok");
        drop(_scope_d);
        let _ = fs::remove_dir_all(dir_d);
    });

    let seen = proxy_seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .all(|target| !target.contains(&format!("127.0.0.1:{internal_port}"))),
        "bypassed internal endpoint must never be sent to proxy: {seen:?}"
    );
    assert!(seen
        .iter()
        .any(|target| target.contains("g23-external.proxy.test/final.bin")));
    assert!(seen
        .iter()
        .any(|target| target.contains("g23-external.proxy.test/mirror.bin")));
    assert!(internal_hits.load(Ordering::SeqCst) >= 3);
}

#[test]
fn mirror_failover_uses_mirror_own_validators_without_leaking_primary_etag() {
    let body: Vec<u8> = (0..160 * 1024).map(|i| (i % 251) as u8).collect();
    let bad_mirror = serve_body(b"tiny");

    // Primary fails with 503 after advertising primary-only validators on `job`.
    let primary_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let primary_url = format!(
        "http://{}/asset.bin",
        primary_listener.local_addr().unwrap()
    );
    thread::spawn(move || {
        while let Ok((mut stream, _)) = primary_listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    // Good mirror serves identical bytes with a different ETag and Last-Modified.
    // If primary's ETag or Last-Modified is leaked via If-Range, it responds 200 with corrupt bytes!
    let mirror_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mirror_url = format!("http://{}/asset.bin", mirror_listener.local_addr().unwrap());
    let mirror_body = Arc::new(body.clone());
    let mirror_if_ranges = Arc::new(Mutex::new(Vec::<String>::new()));
    let mirror_if_ranges_srv = Arc::clone(&mirror_if_ranges);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = mirror_listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range_hdr = None::<String>;
            let mut if_range_hdr = None::<String>;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("range:") {
                    range_hdr = Some(line["range:".len()..].trim().to_string());
                } else if lower.starts_with("if-range:") {
                    if_range_hdr = Some(line["if-range:".len()..].trim().to_string());
                }
            }
            if let Some(ref ifr) = if_range_hdr {
                mirror_if_ranges_srv.lock().unwrap().push(ifr.clone());
                if ifr != "\"mirror-v2\"" {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nETag: \"mirror-v2\"\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong",
                    );
                    continue;
                }
            }
            let Some(range_str) = range_hdr else {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nETag: \"mirror-v2\"\r\nLast-Modified: Tue, 02 Feb 2026 00:00:00 GMT\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    mirror_body.len()
                );
                let _ = stream.write_all(&mirror_body);
                continue;
            };
            let (s, e) = range_str
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let start: usize = s.parse().unwrap();
            let end: usize = e.parse::<usize>().unwrap().min(mirror_body.len() - 1);
            let slice = &mirror_body[start..=end];
            let _ = write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: \"mirror-v2\"\r\nLast-Modified: Tue, 02 Feb 2026 00:00:00 GMT\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                mirror_body.len(),
                slice.len()
            );
            let _ = stream.write_all(slice);
        }
    });

    let (mut job, dir) = temp_job(&primary_url, false, body.len() as u64, 3);
    job.etag = "\"primary-v1\"".into();
    job.last_modified = "Mon, 01 Jan 2026 00:00:00 GMT".into();
    job.mirrors = vec![bad_mirror, mirror_url.clone()];

    let report = run_job_report(&job).unwrap();
    assert_eq!(fs::read(&job.output).unwrap(), body);
    assert_eq!(report.mirrors[0].state, "skipped");
    assert_eq!(report.mirrors[1].state, "active");
    assert!(report.mirrors[1].ranges);

    let seen_ifr = mirror_if_ranges.lock().unwrap().clone();
    assert!(
        !seen_ifr.is_empty(),
        "range workers must send mirror If-Range"
    );
    assert!(
        seen_ifr.iter().all(|v| v == "\"mirror-v2\""),
        "mirror never saw primary validator: {seen_ifr:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn curl_body_refreshes_idle_timer_across_throttle_sleep_and_detects_real_stalls() {
    let spawn_quick_child = || {
        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("cmd");
            cmd.args(["/C", "exit 0"]);
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", "exit 0"]);
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        }
    };

    let (job, dir) = temp_job("http://127.0.0.1:9/curl-stall.bin", true, 0, 1);
    let permit =
        crate::curl_slots::acquire(&job.control, 4, 16, || Ok::<(), EngineError>(())).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        let _ = tx.send(Ok(b"throttled-chunk".to_vec()));
        thread::sleep(Duration::from_millis(30));
    });

    let mut body = CurlBody {
        child: spawn_quick_child(),
        receiver: Some(rx),
        reader: None,
        job: job.clone(),
        dir: dir.clone(),
        buffer: Vec::new(),
        at: 0,
        received: 0,
        limit: None,
        expected: Some(15),
        last_control: Instant::now(),
        // Simulate caller returning after a 120s rate-limiter / hourly-quota sleep.
        idle_since: Instant::now() - Duration::from_secs(120),
        finished: false,
        _permit: permit,
    };

    let mut out = Vec::new();
    body.read_to_end(&mut out).unwrap();
    assert_eq!(out, b"throttled-chunk");
    drop(body);

    // Genuine socket stall with no incoming chunks still times out cleanly.
    let permit_stall =
        crate::curl_slots::acquire(&job.control, 4, 16, || Ok::<(), EngineError>(())).unwrap();
    let (_hold_tx, stall_rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    let mut stalled = CurlBody {
        child: spawn_quick_child(),
        receiver: Some(stall_rx),
        reader: None,
        job,
        dir: dir.clone(),
        buffer: Vec::new(),
        at: 0,
        received: 0,
        limit: None,
        expected: None,
        last_control: Instant::now(),
        idle_since: Instant::now(),
        finished: false,
        _permit: permit_stall,
    };
    let stall_err = stalled
        .next_buffer_with_timeout(Duration::from_millis(80))
        .unwrap_err();
    assert_eq!(stall_err.kind(), std::io::ErrorKind::TimedOut);
    assert!(stall_err.to_string().contains("curl response stalled"));
    drop(stalled);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn system_proxy_lookup_failure_fails_closed_without_dns_leak_or_direct_fallback() {
    use std::net::Ipv4Addr;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let direct_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&direct_hits);
    let srv = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nleak",
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    });

    let dns_target = format!("http://pac-error.example.test:{}/secret.bin", addr.port());
    let direct_loopback = format!("http://{addr}/secret.bin");

    with_test_dns_override(
        "pac-error.example.test",
        vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        || {
            // 1. Unsupported HTTPS system proxy error and PAC evaluation failure both fail closed.
            for proxy_err in [
                "不支持 HTTPS 系统代理 https://corp-proxy.example:443",
                "WinHTTP PAC evaluation failed",
            ] {
                with_test_system_proxy_override("http://", Err(proxy_err.to_string()), || {
                    // `entry_network_scope` must NOT resolve local DNS when system proxy lookup errors.
                    let scope = entry_network_scope(
                        "http://lan-only-secret.corp.test/index",
                        crate::net_policy::SYSTEM_PROXY_SENTINEL,
                    );
                    assert!(
                        matches!(scope, NetworkScope::Public),
                        "entry_network_scope must stay Public on system proxy error"
                    );

                    let parsed = parse_http_url(&dns_target).unwrap();
                    let dest_err = scope
                        .destination_for_url(
                            &dns_target,
                            &parsed,
                            crate::net_policy::SYSTEM_PROXY_SENTINEL,
                            || Ok(()),
                        )
                        .unwrap_err();
                    assert!(
                        dest_err.to_string().contains(proxy_err),
                        "expected fail-closed error `{proxy_err}`, got `{dest_err}`"
                    );

                    // End-to-end `fetch_bytes_limited` (exercises curl-impersonate fallback -> WinHTTP/TCP)
                    // must fail closed with `proxy_err` and NEVER connect directly to `listener`!
                    let fetch_err = fetch_bytes_limited(
                        &direct_loopback,
                        &HashMap::new(),
                        crate::net_policy::SYSTEM_PROXY_SENTINEL,
                        1024,
                    )
                    .unwrap_err();
                    assert!(
                        fetch_err.to_string().contains(proxy_err),
                        "expected fetch fail-closed `{proxy_err}`, got `{fetch_err}`"
                    );
                });
            }
        },
    );

    let _ = srv.join();
    assert_eq!(
        direct_hits.load(Ordering::SeqCst),
        0,
        "system proxy lookup failure must never downgrade to direct connection"
    );
}
