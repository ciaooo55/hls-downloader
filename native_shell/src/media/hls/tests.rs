use super::super::harness::{download_hls, download_hls_with};

impl LiveAudioRecorder {
    fn start(uri: &str, headers: &HashMap<String, String>, proxy: &str, task_dir: &Path) -> Self {
        let parent_control = crate::net_policy::current_throttle_context()
            .map(|ctx| ctx.control)
            .unwrap_or_default();
        Self::start_with_parent(uri, headers, proxy, task_dir, &parent_control, true, 8)
    }
}

impl VodCheckpoint {
    fn has_slot(&self, slot: usize) -> bool {
        self.records.contains_key(&slot.to_string())
    }
}

#[test]
fn redirected_playlist_resolves_children_without_replaying_entry_credentials() {
    use crate::http_engine::serve_redirect_test_responses;
    let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"aes.key\"\n#EXTINF:1,\nvideo.ts\n#EXT-X-ENDLIST\n";
    let (cdn, cdn_server) = serve_redirect_test_responses(vec![
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{manifest}",
            manifest.len()
        ),
        "HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n0123456789abcdef".into(),
    ]);
    let (entry, entry_server) = serve_redirect_test_responses(vec![format!(
        "HTTP/1.1 302 Found\r\nLocation: {cdn}/vod/rendition.m3u8\r\nContent-Length: 0\r\n\r\n"
    )]);
    let url = format!("{entry}/entry.m3u8?token=entry-only");
    let headers = HashMap::from([("Authorization".into(), "Bearer entry-only".into())]);
    crate::media::with_media_headers(&url, &headers, || {
        let playlist = load_playlist(&url, &headers, "").unwrap();
        let segment = &playlist.segments[0];
        assert_eq!(segment.uri, format!("{cdn}/vod/video.ts"));
        let key = segment.key.as_ref().unwrap();
        assert_eq!(key.uri, format!("{cdn}/vod/aes.key"));
        assert_eq!(
            load_key(key, &headers, "", Path::new(""), &mut HashMap::new()).unwrap(),
            b"0123456789abcdef"
        );
    });
    assert!(entry_server.join().unwrap()[0].contains("Bearer entry-only"));
    let requests = cdn_server.join().unwrap();
    assert!(requests[0].starts_with("GET /vod/rendition.m3u8 "));
    assert!(requests[1].starts_with("GET /vod/aes.key "));
    assert!(requests.iter().all(|head| !head.contains("entry-only")));
}

#[test]
fn public_playlist_rejects_private_children() {
    for line in [
        "//127.0.0.1/video.ts",
        "#EXT-X-KEY:METHOD=AES-128,URI=\"http://169.254.169.254/key\"",
        "#EXT-X-MAP:URI=\"http://[::1]/init\"",
        "#EXT-X-PART:DURATION=1,URI=\"http://[::ffff:10.0.0.1]/part\"",
        "#EXT-X-MEDIA:TYPE=AUDIO,URI=\"http://localhost/audio.m3u8\"",
    ] {
        assert!(
            parse_playlist(&format!("#EXTM3U\n{line}"), "https://cdn.example/live.m3u8")
                .unwrap_err()
                .contains("private network"),
            "{line}"
        );
    }
}

#[test]
fn segment_budget_accounts_for_inherited_map_keys() {
    let key = MediaKey {
        method: "AES-128".into(),
        uri: "k".repeat(512),
        iv: Some([0; 16]),
    };
    let map = InitMap {
        uri: "init.mp4".into(),
        key: Some(key.clone()),
        byterange: None,
    };
    let mut budget = std::mem::size_of::<Segment>() + 1_024;
    assert!(charge_segment(&mut budget, "s", None, Some(&map)).is_ok());
    assert!(charge_segment(&mut budget, "s", Some(&key), Some(&map)).is_err());
}

#[test]
fn rejects_invalid_hls_durations_and_ambiguous_maps() {
    let base = "https://cdn.test/live.m3u8";
    for tags in [
        "#EXTINF:NaN,",
        "#EXT-X-TARGETDURATION:inf",
        "#EXT-X-PART:DURATION=-1,URI=\"p.m4s\"",
        "#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXT-X-MAP:URI=\"init.mp4\"",
        "#EXT-X-MAP:URI=\"m\",BYTERANGE=\"4@0\"\n#EXT-X-MAP:URI=\"m\"\n#EXT-X-MAP:URI=\"m\",BYTERANGE=\"4\"",
    ] {
        assert!(super::parse_playlist(&format!("#EXTM3U\n{tags}\ns.ts"), base).is_err());
    }
}

use super::*;
use crate::http_engine::fetch_hls_bytes;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::AtomicUsize;
use std::sync::Condvar;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[test]
fn media_checkpoints_replace_in_deep_unicode_directories() {
    let root = std::env::temp_dir().join(format!("hls-long-media-{}", std::process::id()));
    let mut directory = root.clone();
    for _ in 0..6 {
        directory.push(format!("deep-{}", "测".repeat(35)));
    }
    let path = directory.join("checkpoint.json");
    write_text_atomic(&path, "first").unwrap();
    write_text_atomic(&path, "second").unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "second");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_aes_key_reports_http_status_instead_of_body_limit() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let key = MediaKey {
        method: "AES-128".into(),
        uri: format!("http://{}/key", listener.local_addr().unwrap()),
        iv: None,
    };
    let server = std::thread::spawn(move || {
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
        let _ = reader.get_mut().write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 23\r\nConnection: close\r\n\r\n<html>missing key</html>");
    });
    let error = load_key(
        &key,
        &HashMap::new(),
        "",
        Path::new(""),
        &mut HashMap::new(),
    )
    .unwrap_err();
    server.join().unwrap();
    assert_eq!(error, "HLS key HTTP 404");
}

#[test]
fn playlist_requires_header_before_segment_or_document_content() {
    for text in [
        "<html>#EXTM3U\n#EXTINF:2,\nsegment.ts\n</html>",
        "#EXTM3UX\n#EXTINF:2,\nsegment.ts",
        "#EXTM3U extra\n#EXTINF:2,\nsegment.ts",
        "# error page containing #EXTM3U\nsegment.ts",
        "segment.ts\n#EXTM3U",
    ] {
        assert!(
            parse_playlist(text, "https://cdn.test/live/").is_err(),
            "{text}"
        );
    }
    let playlist = parse_playlist(
        "\u{feff} \r\n  #EXTM3U\r\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST",
        "https://cdn.test/live/",
    )
    .unwrap();
    assert_eq!(playlist.segments.len(), 1);
    assert_eq!(playlist.segments[0].uri, "https://cdn.test/live/segment.ts");
    assert!(playlist.end_list);
}

#[test]
fn init_map_failure_never_becomes_a_reusable_cache_entry() {
    let root = std::env::temp_dir().join(format!("hls-init-cache-{}", std::process::id()));
    let segments = root.join("segments");
    fs::create_dir_all(&segments).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = BufReader::new(&mut stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert!(request.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            drop(request);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\nnot-valid-ciphertext").unwrap();
        }
    });
    let mut map = InitMap {
        uri: format!("http://{address}/init.mp4"),
        byterange: None,
        key: Some(MediaKey {
            method: "AES-128".into(),
            uri: "key".into(),
            iv: Some([0; 16]),
        }),
    };
    let key = map.key.as_ref().unwrap();
    let mut keys = HashMap::from([(key.uri.clone(), vec![0; 16])]);
    let mut maps = HashMap::new();
    let identity = init_map_identity(&map);
    let path = segments.join(format!("init-{}.mp4", &identity[..16]));
    fs::write(&path, b"stale partial file").unwrap();
    for _ in 0..2 {
        assert!(ensure_init_map(
            &map,
            &HashMap::new(),
            "",
            &segments,
            &control,
            &mut keys,
            &mut maps
        )
        .is_err());
        assert!(maps.is_empty());
    }
    map.key = None;
    let identity = init_map_identity(&map);
    let path = segments.join(format!("init-{}.mp4", &identity[..16]));
    fs::write(&path, b"stale partial file").unwrap();
    let fresh = ensure_init_map(
        &map,
        &HashMap::new(),
        "",
        &segments,
        &control,
        &mut keys,
        &mut maps,
    )
    .unwrap();
    assert_eq!(fs::read(&fresh).unwrap(), b"not-valid-ciphertext");
    fs::write(&control, "pause").unwrap();
    assert_eq!(
        ensure_init_map(
            &map,
            &HashMap::new(),
            "",
            &segments,
            &control,
            &mut keys,
            &mut maps
        )
        .unwrap(),
        fresh
    );
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn vod_identity_tracks_effective_encryption_iv_and_method() {
    let playlist = parse_playlist(
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXTINF:1,\nseg.ts\n#EXT-X-ENDLIST\n",
        "https://cdn.test/list.m3u8",
    )
    .unwrap();
    let segment = &playlist.segments[0];
    let mut key = segment.key.clone().unwrap();
    let implicit = vod_segment_identity(segment, 7, Some(&key), None);
    key.iv = Some(sequence_iv(7));
    assert_eq!(implicit, vod_segment_identity(segment, 7, Some(&key), None));
    key.iv = Some(sequence_iv(8));
    assert_ne!(implicit, vod_segment_identity(segment, 7, Some(&key), None));
    key.iv = Some(sequence_iv(7));
    key.method = "NONE".into();
    assert_ne!(implicit, vod_segment_identity(segment, 7, Some(&key), None));
}

#[test]
fn segment_streams_before_eof_and_preserves_old_file_when_stopped() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;
    for ranged in [false, true] {
        for action in ["pause", "cancel"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let root = std::env::temp_dir().join(format!("hls-stream-stop-{}", address.port()));
            fs::create_dir_all(&root).unwrap();
            let output = root.join("segment.ts");
            let staged = root.join(".segment.ts.part");
            let control = root.join("control");
            fs::write(&control, "run").unwrap();
            fs::write(&output, b"previous completed segment").unwrap();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let headers = if ranged {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4194303/4194304\r\nContent-Length: 4194304\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 4194304\r\n\r\n"
                };
                reader.get_mut().write_all(headers.as_bytes()).unwrap();
                reader
                    .get_mut()
                    .write_all(&vec![7; 2 * 1024 * 1024])
                    .unwrap();
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
            });
            let mut segment = parse_playlist(
                "#EXTM3U\n#EXTINF:1,\nsegment.ts\n",
                &format!("http://{address}/index.m3u8"),
            )
            .unwrap()
            .segments
            .remove(0);
            segment.byterange = ranged.then_some((0, 4 * 1024 * 1024));
            let worker_output = output.clone();
            let worker_control = control.clone();
            let (result_tx, result_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                result_tx
                    .send(
                        download_segment(
                            &segment,
                            &HashMap::new(),
                            "",
                            &worker_output,
                            &worker_control,
                            None,
                            None,
                            0,
                            true,
                            RetryPolicy::vod(),
                        )
                        .map_err(String::from),
                    )
                    .unwrap();
            });
            let ready = ready_rx.recv_timeout(Duration::from_secs(5));
            let deadline = Instant::now() + Duration::from_secs(3);
            while file_len(&staged) == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let streamed = file_len(&staged) > 0;
            fs::write(&control, action).unwrap();
            let stopped = result_rx.recv_timeout(Duration::from_secs(2));
            let _ = release_tx.send(());
            server.join().unwrap();
            worker.join().unwrap();
            let saved = fs::read(&output).unwrap();
            let leftover = staged.exists();
            let sidecar = fs::read_dir(&root).unwrap().flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with("response.json")
            });
            fs::remove_dir_all(root).unwrap();
            ready.unwrap();
            assert!(streamed, "data must reach provisional output before EOF");
            assert_eq!(
                stopped.unwrap().unwrap_err(),
                if action == "pause" {
                    "paused"
                } else {
                    "canceled"
                }
            );
            assert_eq!(saved, b"previous completed segment");
            assert!(!leftover);
            assert!(!sidecar);
        }
    }
}

#[test]
#[ignore = "Explicit five-run local transport benchmark; not a media decode test"]
fn hls_segment_transfer_benchmark() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let root = std::env::temp_dir().join(format!("hls-segment-bench-{}", address.port()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let block: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let sent = block.clone();
    let total = 32 * 1024 * 1024;
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let stream = reader.get_mut();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        for _ in 0..total / sent.len() {
            stream.write_all(&sent).unwrap();
        }
    });
    let segment = parse_playlist(
        "#EXTM3U\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n",
        &format!("http://{address}/index.m3u8"),
    )
    .unwrap()
    .segments
    .remove(0);
    let output = root.join("segment.ts");
    let start = std::time::Instant::now();
    let result = download_segment(
        &segment,
        &HashMap::new(),
        "",
        &output,
        &control,
        None,
        None,
        0,
        true,
        RetryPolicy::vod(),
    )
    .map_err(String::from);
    let elapsed = start.elapsed().as_secs_f64();
    server.join().unwrap();
    let checked = (|| -> Result<(), String> {
        result?;
        let mut file = fs::File::open(&output).map_err(|e| e.to_string())?;
        assert_eq!(file.metadata().unwrap().len(), total as u64);
        let mut received = vec![0; block.len()];
        for _ in 0..total / block.len() {
            file.read_exact(&mut received).map_err(|e| e.to_string())?;
            assert_eq!(received, block);
        }
        Ok(())
    })();
    fs::remove_dir_all(root).unwrap();
    checked.unwrap();
    eprintln!(
        "HLS_SEGMENT_BENCH bytes={total} seconds={elapsed:.6} mib_per_sec={:.3}",
        32.0 / elapsed
    );
}

#[test]
fn segment_retries_only_recoverable_requests() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let root = std::env::temp_dir().join(format!(
        "hls-segment-retry-{}-{}",
        std::process::id(),
        address.port()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let requests = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let seen = Arc::clone(&requests);
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            if server_stop.load(Ordering::SeqCst) {
                break;
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let target = line.split_whitespace().nth(1).unwrap().to_string();
            let mut range = false;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                range |= line.to_ascii_lowercase().starts_with("range:");
            }
            let hit = {
                let mut counts = seen.lock().unwrap();
                let count = counts.entry(target.clone()).or_default();
                *count += 1;
                *count
            };
            let route = target.trim_start_matches('/').trim_start_matches("range-");
            let status = match route {
                "transient" if hit < 3 => 503,
                "exhausted" => 503,
                "no-range" => 200,
                _ => route
                    .parse::<u16>()
                    .unwrap_or(if range { 206 } else { 200 }),
            };
            let body = b"ABCDEF";
            let truncated = route == "truncated" && hit == 1;
            let range_header = if status == 206 {
                "Content-Range: bytes 0-5/6\r\n"
            } else {
                ""
            };
            let header = format!("HTTP/1.1 {status} Test\r\nContent-Length: 6\r\n{range_header}Connection: close\r\n\r\n");
            let _ = reader.get_mut().write_all(header.as_bytes());
            let _ = reader
                .get_mut()
                .write_all(if truncated { &body[..2] } else { body });
        }
    });
    // 先完成所有场景并停止服务器，再断言；旧逻辑失败时也不会遗留测试线程。
    let mut outcomes = Vec::new();
    for range in [false, true] {
        for route in [
            "401",
            "403",
            "404",
            "410",
            "416",
            "transient",
            "exhausted",
            "truncated",
            "no-range",
            "write",
            "cipher",
        ] {
            if !range && route == "no-range" {
                continue;
            }
            let target = format!("{}{}", if range { "range-" } else { "" }, route);
            let playlist = parse_playlist(
                &format!("#EXTM3U\n#EXTINF:1,\n{target}\n#EXT-X-ENDLIST\n"),
                &format!("http://{address}/index.m3u8"),
            )
            .unwrap();
            let mut segment = playlist.segments[0].clone();
            segment.byterange = range.then_some((0, 6));
            let output = if route == "write" {
                let parent = root.join(format!("blocked-{range}"));
                fs::write(&parent, b"file, not a directory").unwrap();
                parent.join("segment.ts")
            } else {
                root.join(format!("{target}.ts"))
            };
            let key = MediaKey {
                method: "AES-128".into(),
                uri: String::new(),
                iv: None,
            };
            let key_bytes = vec![0; 16];
            let encrypted = route == "cipher";
            let result = download_segment(
                &segment,
                &HashMap::new(),
                "hls-downloader://direct-proxy",
                &output,
                &control,
                encrypted.then_some(&key_bytes),
                encrypted.then_some(&key),
                0,
                true,
                RetryPolicy::vod(),
            )
            .map_err(String::from);
            let count = requests
                .lock()
                .unwrap()
                .get(&format!("/{target}"))
                .copied()
                .unwrap_or(0);
            let saved = fs::read(&output).ok();
            outcomes.push((target, result, count, saved));
        }
    }
    stop.store(true, Ordering::SeqCst);
    drop(TcpStream::connect(address).unwrap());
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
    for (target, result, count, saved) in outcomes {
        let route = target.trim_start_matches("range-");
        let expected = match route {
            "transient" | "exhausted" => 3,
            "truncated" => 2,
            "write" => 0,
            _ => 1,
        };
        eprintln!("{target}: requests={count}, result={result:?}");
        if route == "403" {
            // 通用传输在 403 后可尝试一次已有的浏览器身份传输；不能再重跑整个分片。
            assert!((1..=2).contains(&count), "{target}: {result:?}");
        } else {
            assert_eq!(count, expected, "{target}: {result:?}");
        }
        if matches!(route, "transient" | "truncated") {
            assert!(result.is_ok(), "{target}: {result:?}");
            assert_eq!(saved.as_deref(), Some(b"ABCDEF".as_slice()), "{target}");
        } else {
            assert!(result.is_err(), "{target}: {result:?}");
            assert!(saved.is_none(), "{target}: invalid segment was published");
            if let Ok(status) = route.parse::<u16>() {
                assert!(
                    result.unwrap_err().contains(&format!("HTTP {status}")),
                    "{target}: actual response status lost"
                );
            }
        }
    }
}

#[test]
fn optional_ts_remux_falls_back_to_the_concatenated_stream() {
    let root = std::env::temp_dir().join(format!(
        "hls-remux-fallback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let origin = super::super::harness::serve_dynamic(Arc::new(move |path, _| {
        Some(match path {
            "/index.m3u8" => b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\ns0.ts\n#EXTINF:4,\ns1.ts\n#EXT-X-ENDLIST\n".to_vec(),
            "/s0.ts" => b"first-".to_vec(),
            _ => b"second".to_vec(),
        })
    }));
    for remux in [false, true] {
        let merged = download_hls_with(
            &format!("{}/index.m3u8", origin.base),
            &HashMap::new(),
            "",
            &root,
            &control,
            HlsDownloadOptions {
                concurrency: 1,
                download_subtitles: false,
                remux_ts_to_mp4: remux,
                ..HlsDownloadOptions::default()
            },
        )
        .unwrap();
        // Invalid TS cannot be remuxed: the setting must never lose the download.
        assert_eq!(fs::read(&merged).unwrap(), b"first-second", "remux={remux}");
        assert!(!root.join(REMUX_STAGING_TS).exists(), "remux={remux}");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn separate_vod_audio_opens_preview_before_track_completion_and_resumes_both_tracks() {
    let root = std::env::temp_dir().join(format!(
        "hls-interleaved-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&requests);
    let server_root = root.clone();
    let phase = Arc::new(AtomicUsize::new(0));
    let server_phase = Arc::clone(&phase);
    let preview_seen = Arc::new(AtomicBool::new(false));
    let server_preview_seen = Arc::clone(&preview_seen);
    let flushes_at_first_segment = Arc::new(std::sync::OnceLock::new());
    let server_flushes = Arc::clone(&flushes_at_first_segment);
    let origin = super::super::harness::serve_dynamic(Arc::new(move |path, _| {
        seen.lock().unwrap().push(path.to_string());
        let phase = server_phase.load(Ordering::SeqCst);
        if path.ends_with(".ts") {
            server_flushes.get_or_init(|| super::super::preview::ready_disk_flushes(&server_root));
        }
        if (phase == 0 && path == "/a1.ts") || (phase == 1 && path == "/v1.ts") {
            if phase == 0 {
                server_preview_seen
                    .store(server_root.join("preview.m3u8").is_file(), Ordering::SeqCst);
            }
            fs::write(server_root.join("control"), "pause").unwrap();
        }
        Some(match path {
            "/master.m3u8" => b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,AUDIO=\"a\"\nvideo.m3u8\n".to_vec(),
            "/video.m3u8" => b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nv0.ts\n#EXTINF:4,\nv1.ts\n#EXT-X-ENDLIST\n".to_vec(),
            "/audio.m3u8" => b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na0.ts\n#EXTINF:1,\na1.ts\n#EXTINF:1,\na2.ts\n#EXTINF:1,\na3.ts\n#EXTINF:1,\na4.ts\n#EXT-X-ENDLIST\n".to_vec(),
            _ => b"fragment bytes".to_vec(),
        })
    }));
    let run = || {
        download_hls_with(
            &format!("{}/master.m3u8", origin.base),
            &HashMap::new(),
            "",
            &root,
            &control,
            HlsDownloadOptions {
                concurrency: 1,
                download_subtitles: false,
                ..HlsDownloadOptions::default()
            },
        )
    };
    assert_eq!(run().unwrap_err(), "paused");
    assert!(preview_seen.load(Ordering::SeqCst));
    assert_eq!(flushes_at_first_segment.get(), Some(&1));
    let video = root.join("segments/000000.ts");
    let audio = root.join("audio/segments/000000.ts");
    assert_eq!(fs::read(&video).unwrap(), b"fragment bytes");
    assert_eq!(fs::read(&audio).unwrap(), b"fragment bytes");
    assert!(super::super::preview::is_ready(
        &root,
        "audio/segments/000000.ts"
    ));
    assert!(!root.join("audio/segments/000004.ts").exists());
    let playlist = fs::read_to_string(root.join("audio/preview-audio.m3u8")).unwrap();
    assert!(playlist.contains("000004.ts") && playlist.contains("#EXT-X-ENDLIST"));
    phase.store(1, Ordering::SeqCst);
    fs::write(&control, "run").unwrap();
    assert_eq!(run().unwrap_err(), "paused");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.iter().filter(|path| *path == "/v0.ts").count(), 1);
    assert_eq!(requests.iter().filter(|path| *path == "/a0.ts").count(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn buffered_preview_waits_for_contiguous_segments_and_external_audio() {
    let root = std::env::temp_dir().join(format!(
        "hls-preview-prefix-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("segments")).unwrap();
    let playlist = parse_playlist("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n#EXTINF:5,\nb.ts\n#EXTINF:2,\nc.ts\n#EXT-X-ENDLIST\n", "https://cdn.test/v.m3u8").unwrap();
    let prepared: Vec<_> = playlist
        .segments
        .into_iter()
        .enumerate()
        .map(|(slot, segment)| {
            let path = root.join(format!("segments/{slot:06}.ts"));
            fs::write(&path, b"complete fragment").unwrap();
            let timeline_sequence = segment.media_sequence;
            PreparedSegment {
                segment,
                identity: slot.to_string(),
                timeline_sequence,
                slot,
                path,
                init_map_path: None,
                key_bytes: None,
                needs_download: true,
            }
        })
        .collect();
    let mut landed = HashSet::from([prepared[1].path.clone()]);
    write_buffered_preview(&root, &[], &prepared, &landed, 6.0, false).unwrap();
    assert!(!root.join("preview.m3u8").exists());
    landed.insert(prepared[0].path.clone());
    write_buffered_preview(&root, &[], &prepared, &landed, 6.0, true).unwrap();
    assert!(!root.join("preview.m3u8").exists());
    fs::create_dir_all(root.join("audio")).unwrap();
    fs::write(root.join("audio/local.m3u8"), "#EXTM3U\n#EXT-X-ENDLIST\n").unwrap();
    write_buffered_preview(&root, &[], &prepared, &landed, 6.0, true).unwrap();
    let video = fs::read_to_string(root.join("local.m3u8")).unwrap();
    assert!(video.contains("000000.ts") && video.contains("000001.ts"));
    assert!(!video.contains("000002.ts") && !video.contains("#EXT-X-ENDLIST"));
    assert!(fs::read_to_string(root.join("preview.m3u8"))
        .unwrap()
        .contains("audio/preview-audio.m3u8"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn selected_external_audio_failure_fails_vod_and_live_hls_downloads() {
    for live in [false, true] {
        let mut files = HashMap::new();
        files.insert(
            "/master.m3u8".into(),
            b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720,AUDIO=\"aud\"\nvideo.m3u8\n"
                .to_vec(),
        );
        files.insert(
            "/video.m3u8".into(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nvideo.ts\n#EXT-X-ENDLIST\n".to_vec(),
        );
        files.insert("/video.ts".into(), b"VIDEO".to_vec());
        let origin = super::super::harness::serve_files(files);
        let dir = std::env::temp_dir().join(format!(
            "hls-selected-audio-failure-{}-{}-{live}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let control = dir.join("control");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&control, "run").unwrap();

        let error = download_hls_with(
            &format!("{}/master.m3u8", origin.base),
            &HashMap::new(),
            "",
            &dir,
            &control,
            HlsDownloadOptions {
                live,
                ..HlsDownloadOptions::default()
            },
        )
        .unwrap_err();
        assert!(error.contains("not an HLS playlist"), "{error}");
        assert!(!dir.join("merged.mp4").exists());
        assert!(!dir.join("muxed.mp4").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn dropping_live_audio_interrupts_its_request_without_canceling_the_parent() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let root =
        std::env::temp_dir().join(format!("hls-live-audio-stop-{}-{port}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let parent_control = root.join("control");
    fs::write(&parent_control, "run").unwrap();
    let (requested_tx, requested_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        requested_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        let _ = reader
            .get_mut()
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    let (drop_tx, drop_rx) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let worker_root = root.clone();
    let context = crate::net_policy::ThrottleContext {
        control: parent_control.clone(),
        ..Default::default()
    };
    let worker = std::thread::spawn(move || {
        let recorder = crate::net_policy::with_throttle_context(Some(context), || {
            LiveAudioRecorder::start(
                &format!("http://127.0.0.1:{port}/audio.m3u8"),
                &HashMap::new(),
                "hls-downloader://direct-proxy",
                &worker_root,
            )
        });
        drop_rx.recv().unwrap();
        drop(recorder);
        done_tx.send(()).unwrap();
    });
    requested_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    drop_tx.send(()).unwrap();
    // 服务端保持阻塞，不能通过关闭连接使停止检查偶然通过。
    let stopped = done_rx.recv_timeout(Duration::from_secs(3)).is_ok();
    release_tx.send(()).unwrap();
    server.join().unwrap();
    worker.join().unwrap();
    let parent_state = fs::read_to_string(&parent_control).unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        stopped,
        "audio worker waited for the server instead of its own cancel signal"
    );
    assert_eq!(
        parent_state, "run",
        "audio cleanup must not cancel the parent task"
    );
}

#[test]
fn live_audio_recorder_finish_reports_thread_panic() {
    let dir = std::env::temp_dir().join(format!(
        "hls-live-audio-panic-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut recorder = LiveAudioRecorder {
        control: dir.join("audio.control"),
        parent_control: PathBuf::new(),
        finishing: Arc::new(AtomicBool::new(false)),
        handle: Some(std::thread::spawn(|| -> Result<PathBuf, String> {
            panic!("intentional live audio worker panic")
        })),
    };

    let error = recorder.finish().unwrap_err();
    assert!(error.contains("panicked"), "{error}");
    assert!(recorder.finish().unwrap().is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn download_rejects_master_playlists_in_media_positions() {
    for (case, expected_requests) in [("self", 2), ("nested", 2), ("audio", 4), ("reload", 2)] {
        let root = std::env::temp_dir().join(format!(
            "hls-master-position-{case}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let requested = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requested);
        let stop = control.clone();
        let origin = super::super::harness::serve_dynamic(Arc::new(move |path, hit| {
            let count = {
                let mut requests = seen.lock().unwrap();
                requests.push(path.to_string());
                requests.len()
            };
            // Bound the unfixed empty-playlist loop without timing-dependent cancellation.
            if count >= 6 {
                fs::write(&stop, "cancel").unwrap();
            }
            Some(match (case, path) {
                ("self", _) => b"#EXTM3U\n#EXT-X-TARGETDURATION:0.01\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nmaster.m3u8\n".to_vec(),
                ("nested", "/master.m3u8") => b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nnested.m3u8\n".to_vec(),
                ("nested", _) => b"#EXTM3U\n#EXT-X-TARGETDURATION:0.01\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nvideo.m3u8\n".to_vec(),
                ("audio", "/master.m3u8") => b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Audio\",URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"a\"\nvideo.m3u8\n".to_vec(),
                ("audio", "/video.m3u8") => b"#EXTM3U\n#EXTINF:1,\nvideo.ts\n#EXT-X-ENDLIST\n".to_vec(),
                ("audio", _) => b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\naudio-leaf.m3u8\n".to_vec(),
                ("reload", _) if hit == 1 => b"#EXTM3U\n#EXT-X-TARGETDURATION:0.01\n#EXT-X-GAP\n#EXTINF:1,\nmissing.ts\n".to_vec(),
                _ => b"#EXTM3U\n#EXT-X-TARGETDURATION:0.01\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nmaster.m3u8\n".to_vec(),
            })
        }));
        let error = download_hls_with(
            &format!("{}/master.m3u8", origin.base),
            &HashMap::new(),
            "hls-downloader://direct-proxy",
            &root,
            &control,
            HlsDownloadOptions {
                remux_ts_to_mp4: false,
                ..Default::default()
            },
        )
        .unwrap_err();
        let requests = requested.lock().unwrap().clone();
        fs::remove_dir_all(&root).unwrap();
        assert!(
            error.contains("主清单"),
            "{case}: {error}; requests={requests:?}"
        );
        assert_eq!(requests.len(), expected_requests, "{case}: {requests:?}");
    }
}

#[test]
fn live_audio_master_cannot_start_another_audio_recorder() {
    let root = std::env::temp_dir().join(format!(
        "hls-audio-recursion-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let requested = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requested);
    let stop = control.clone();
    let origin = super::super::harness::serve_dynamic(Arc::new(move |path, _| {
        let count = {
            let mut requests = seen.lock().unwrap();
            requests.push(path.to_string());
            requests.len()
        };
        if count >= 6 {
            fs::write(&stop, "cancel").unwrap();
        }
        Some(if path == "/master.m3u8" {
            b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Audio\",URI=\"master.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"a\"\nleaf.m3u8\n".to_vec()
        } else {
            b"#EXTM3U\n#EXT-X-TARGETDURATION:0.01\n#EXT-X-GAP\n#EXTINF:1,\nmissing.ts\n".to_vec()
        })
    }));
    let mut recorder = LiveAudioRecorder::start_with_parent(
        &format!("{}/master.m3u8", origin.base),
        &HashMap::new(),
        "hls-downloader://direct-proxy",
        &root,
        &control,
        true,
        8,
    );
    let error = recorder.handle.take().unwrap().join().unwrap().unwrap_err();
    let nested_audio = root.join("audio/audio").exists();
    let requests = requested.lock().unwrap().clone();
    drop(recorder);
    fs::remove_dir_all(&root).unwrap();
    assert!(!nested_audio);
    assert!(error.contains("外部音轨"), "{error}; requests={requests:?}");
    assert_eq!(requests, ["/master.m3u8"]);
}

#[test]
fn master_prefers_resolution_over_audio_only() {
    let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720,CODECS=\"avc1.42e01e\",AUDIO=\"aud\"\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1920x1080,CODECS=\"avc1.640028\",AUDIO=\"aud\"\nhigh.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\naudio.m3u8\n";
    let playlist = parse_playlist(text, "https://cdn.test/master.m3u8").unwrap();
    assert!(playlist.is_master);
    assert_eq!(
        select_variant_for(&playlist, 800_000, 0, "").unwrap().uri,
        "https://cdn.test/low.m3u8"
    );
    assert_eq!(
        select_variant_for(&playlist, 0, 720, "").unwrap().uri,
        "https://cdn.test/low.m3u8"
    );
    assert_eq!(variant_choices(&playlist)[0].height, 1080);
    assert_eq!(audio_choices(&playlist).len(), 1);
    assert_eq!(audio_choices(&playlist)[0].kind, "audio");
    assert_eq!(
        select_audio_track(
            &playlist,
            select_variant_for(&playlist, 0, 0, "").unwrap(),
            "English"
        )
        .unwrap()
        .name,
        "English"
    );
}

#[test]
fn exact_variant_survives_rotated_query_and_relative_paths() {
    let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\na.m3u8?token=new\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\nb.m3u8?token=new\n";
    let playlist = parse_playlist(text, "https://cdn.test/media/master.m3u8").unwrap();
    let second = &playlist.variants[1];
    for id in [
        &second.uri,
        "https://CDN.test:443/media/b.m3u8?token=old#video",
        "./b.m3u8?token=old",
        "/media/b.m3u8",
    ] {
        assert_eq!(
            select_variant_for(&playlist, 5_000_000, 1080, id),
            Some(second)
        );
    }
    assert_eq!(
        select_variant_for(
            &playlist,
            5_000_000,
            1080,
            "https://other.test/media/b.m3u8"
        ),
        Some(&playlist.variants[0])
    );
}

#[test]
fn ambiguous_rotated_variant_uses_quality_or_falls_back() {
    let playlist = parse_playlist(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=9000\nother.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nshared.m3u8?id=a\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nshared.m3u8?id=b\n",
        "https://cdn.test/master.m3u8",
    ).unwrap();
    let rotated = "shared.m3u8?token=old";
    assert_eq!(
        select_variant_for(&playlist, 0, 0, rotated),
        Some(&playlist.variants[0])
    );
    assert_eq!(
        select_variant_for(&playlist, 8500, 0, rotated),
        Some(&playlist.variants[2])
    );
    assert_eq!(
        select_variant_for(&playlist, 1000, 0, "shared.m3u8?id=b"),
        Some(&playlist.variants[2])
    );
}

#[test]
fn non_http_segment_uris_are_dropped() {
    let text = "#EXTM3U\n#EXTINF:1,\nfile:///C:/Windows/win.ini\n#EXTINF:1,\nseg.ts\n#EXTINF:1,\ndata:text/plain,x\n";
    let playlist = parse_playlist(text, "https://cdn.test/a.m3u8").unwrap();
    assert_eq!(playlist.segments.len(), 1);
    assert_eq!(playlist.segments[0].uri, "https://cdn.test/seg.ts");
    assert_eq!(
        super::super::resolve_http_uri("https://cdn.test/a.m3u8", "file:///C:/secret"),
        ""
    );
    assert_eq!(
        super::super::resolve_http_uri("https://cdn.test/a.m3u8", "javascript:alert(1)"),
        ""
    );
    assert_eq!(
        super::super::resolve_http_uri("https://cdn.test/a.m3u8", "\u{feff}javascript:alert(1)"),
        ""
    );
    assert_eq!(
        super::super::resolve_http_uri("https://cdn.test/a.m3u8", "https://cdn.test/x.ts\0y"),
        ""
    );
    assert_eq!(
        super::super::resolve_http_uri("https://cdn.test/a.m3u8", "//cdn2.test/x.ts"),
        "https://cdn2.test/x.ts"
    );
}

#[test]
fn signed_access_query_is_inherited_only_by_same_origin_children() {
    assert_eq!(
        super::super::resolve_http_uri(
            "https://cdn.test/master.m3u8?token=secret&pkey=key&_HLS_msn=9",
            "variant.m3u8?quality=hd",
        ),
        "https://cdn.test/variant.m3u8?quality=hd&token=secret&pkey=key"
    );
    assert_eq!(
        super::super::resolve_http_uri(
            "https://cdn.test/master.m3u8?token=secret",
            "https://other.test/segment.ts",
        ),
        "https://other.test/segment.ts"
    );
}

#[test]
fn byterange_offsets_continue_per_resource_and_map_ranges_are_preserved() {
    let playlist = parse_playlist(
        "#EXTM3U\n#EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@100\nmedia.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:3\nmedia.mp4\n",
        "https://cdn.test/index.m3u8",
    )
    .unwrap();
    assert_eq!(playlist.map_byterange, Some((0, 100)));
    assert_eq!(playlist.segments[0].byterange, Some((100, 4)));
    assert_eq!(playlist.segments[1].byterange, Some((104, 3)));
    assert!(parse_playlist(
        "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:3\nmedia.mp4\n",
        "https://cdn.test/index.m3u8",
    )
    .unwrap_err()
    .contains("缺少起始偏移"));
    for middle in [
        "#EXTINF:1,\nother.ts\n",
        "#EXTINF:1,\n#EXT-X-BYTERANGE:2@0\nother.mp4\n",
        "#EXTINF:1,\nmedia.mp4\n",
    ] {
        let text = format!("#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:4@100\nmedia.mp4\n{middle}#EXTINF:1,\n#EXT-X-BYTERANGE:3\nmedia.mp4\n");
        assert!(parse_playlist(&text, "https://cdn.test/index.m3u8").is_err());
    }
}

#[test]
fn master_collects_subtitle_renditions() {
    let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.vtt\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720,SUBTITLES=\"subs\"\nindex.m3u8\n";
    let playlist = parse_playlist(text, "https://cdn.test/master.m3u8").unwrap();
    let variant = select_variant_for(&playlist, 0, 0, "").unwrap();
    assert_eq!(
        select_subtitles(&playlist, variant)[0].uri.as_deref(),
        Some("https://cdn.test/en.vtt")
    );
}

#[test]
fn subtitle_language_cannot_escape_subs_dir() {
    assert_eq!(sanitize_label("../Startup/pwn", "und"), "Startup_pwn");
}

#[test]
fn keyformat_com_apple_is_rejected() {
    let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,KEYFORMAT=\"com.apple.streamingkeydelivery\",URI=\"skd://x\"\n#EXTINF:1,\na.ts\n";
    let error = parse_playlist(text, "https://cdn.test/a.m3u8").unwrap_err();
    assert!(error.contains("SAMPLE-AES") || error.contains("KEYFORMAT") || error.contains("DRM"));
}

#[test]
fn media_playlist_keeps_map_parts_and_endlist() {
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-PART:DURATION=0.333,URI=\"part0.m4s\"\n#EXTINF:4,\nseg.ts\n#EXT-X-ENDLIST\n";
    let playlist = parse_playlist(text, "https://cdn.test/index.m3u8").unwrap();
    assert!(playlist.end_list);
    assert_eq!(
        playlist.map_uri.as_deref(),
        Some("https://cdn.test/init.mp4")
    );
    assert_eq!(playlist.segments.len(), 2);
    assert!(playlist.segments[0].is_part);
}

#[test]
fn sample_aes_is_rejected() {
    let text = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:1,\na.ts\n";
    let error = parse_playlist(text, "https://cdn.test/a.m3u8").unwrap_err();
    assert!(error.contains("SAMPLE-AES"));
}

#[test]
fn vod_ts_rejects_bad_segments_and_preserves_unrelated_checkpoints() {
    let dir = std::env::temp_dir().join(format!("hls-vod-ts-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let control = dir.join("control");
    fs::write(&control, "run").unwrap();
    let mut entries = [0, 1, 2].map(|seq| TimelineEntry {
        identity: format!("id-{seq}"),
        uri: format!("https://cdn.test/{seq}.ts"),
        media_sequence: seq,
        part_index: None,
        path: dir.join(format!("{seq}.ts")),
        duration: 1.0,
        discontinuity: false,
        init_map_path: None,
    });
    // 正常分片的首尾视频 PES 时间戳相隔 65536 个时钟周期。
    let packet = |tick: u8| {
        let mut bytes = [0xff; 188];
        bytes[..18].copy_from_slice(&[
            0x47, 0x40, 0, 0x10, 0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5, 0x21, 0, tick, 0, 1,
        ]);
        bytes
    };
    let mut first = [packet(1); 300].concat();
    first.extend(packet(5));
    fs::write(&entries[0].path, &first).unwrap();
    let mut large = [packet(13); 300].concat();
    large.extend(packet(17));
    fs::write(&entries[2].path, large).unwrap();
    for bad in [vec![0; 376], [packet(7); 2].concat(), first.clone()] {
        fs::write(&entries[1].path, &bad).unwrap();
        let mut vod = VodCheckpoint::load(&dir);
        for (slot, entry) in entries.iter().enumerate() {
            vod.remember(slot, &entry.identity, file_len(&entry.path));
        }
        assert!(validate_vod_ts(&entries, &mut vod, &dir, &control).is_err());
        let saved = VodCheckpoint::load(&dir);
        assert_eq!(saved.has_slot(0), bad != first);
        assert!(!saved.has_slot(1));
        assert!(saved.has_slot(2));
    }
    entries[1].discontinuity = true;
    validate_vod_ts(&entries, &mut VodCheckpoint::load(&dir), &dir, &control).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn vod_playlist_concatenates_ts_segments() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let count = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..count]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let body: &[u8] = if path.ends_with(".m3u8") {
                b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.ts\n#EXTINF:1,\nb.ts\n#EXT-X-ENDLIST\n"
            } else if path.ends_with("a.ts") {
                b"AAA"
            } else {
                b"BBB"
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    let dir = std::env::temp_dir().join(format!("hls-vod-{}", std::process::id()));
    let control = dir.join("control");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&control, "run").unwrap();
    let merged = download_hls(
        &format!("http://127.0.0.1:{port}/index.m3u8"),
        &HashMap::new(),
        "",
        &dir,
        &control,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read(&merged).unwrap(), b"AAABBB");
    let playlist = std::fs::read_to_string(dir.join("local.m3u8")).unwrap();
    assert!(playlist.contains("#EXT-X-ENDLIST"));
    assert!(playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn authenticated_vod_pause_resume_reuses_completed_segments() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let blocked_segment_seen = Arc::new(AtomicBool::new(false));
    let release_blocked_segment = Arc::new((Mutex::new(false), Condvar::new()));
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));

    let server_stop = Arc::clone(&stop);
    let server_seen = Arc::clone(&blocked_segment_seen);
    let server_release = Arc::clone(&release_blocked_segment);
    let server_requests = Arc::clone(&requests);
    let server = thread::spawn(move || {
        while !server_stop.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            // Windows 接受的连接可能继承非阻塞模式，不能把尚未到达的请求当作断线。
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let end_of_headers = line == "\r\n" || line == "\n";
                        request.push_str(&line);
                        if end_of_headers {
                            break;
                        }
                    }
                }
            }
            // HTTP 客户端可能先建立连接再放弃；空连接不是一次未授权请求。
            if request.is_empty() {
                continue;
            }
            let target = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let path = target.split('?').next().unwrap_or(target);
            let authorized = request.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization")
                        && value.trim() == "Bearer hls-v7-test"
                })
            });
            if let Ok(mut log) = server_requests.lock() {
                log.push(format!("{path}|{authorized}"));
            }
            let (status, body): (u16, &[u8]) = if !authorized {
                (401, b"unauthorized")
            } else if path == "/vod.m3u8" {
                (
                    200,
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nvod/a.ts\n#EXTINF:1,\nvod/b.ts\n#EXT-X-ENDLIST\n",
                )
            } else if path == "/vod/a.ts" {
                (200, b"AAA")
            } else if path == "/vod/b.ts" {
                if !server_seen.swap(true, Ordering::SeqCst) {
                    let (lock, wake) = &*server_release;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = wake.wait(released).unwrap();
                    }
                }
                (200, b"BBB")
            } else {
                (404, b"not found")
            };
            let header = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = reader.get_mut().write_all(header.as_bytes());
            let _ = reader.get_mut().write_all(body);
        }
    });

    let dir = std::env::temp_dir().join(format!(
        "hls-auth-vod-resume-{}-{}",
        std::process::id(),
        port
    ));
    let control = dir.join("control");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&control, "run").unwrap();
    let url = format!("http://127.0.0.1:{port}/vod.m3u8");
    let empty_headers = HashMap::new();
    let (status, _) = fetch_hls_bytes(&url, &empty_headers, "").unwrap();
    assert_eq!(status, 401, "the fixture must reject missing credentials");

    let mut headers = HashMap::new();
    headers.insert("Authorization".into(), "Bearer hls-v7-test".into());
    let first_headers = headers.clone();
    let first_dir = dir.clone();
    let first_control = control.clone();
    let first_url = url.clone();
    let first = thread::spawn(move || {
        download_hls_with(
            &first_url,
            &first_headers,
            "",
            &first_dir,
            &first_control,
            HlsDownloadOptions {
                concurrency: 1,
                ..HlsDownloadOptions::default()
            },
        )
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while !blocked_segment_seen.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "server did not receive the second segment"
        );
        thread::sleep(Duration::from_millis(5));
    }
    std::fs::write(&control, "pause").unwrap();
    let (lock, wake) = &*release_blocked_segment;
    *lock.lock().unwrap() = true;
    wake.notify_all();
    assert_eq!(first.join().unwrap().unwrap_err(), "paused");

    std::fs::write(&control, "run").unwrap();
    let merged = download_hls_with(
        &url,
        &headers,
        "",
        &dir,
        &control,
        HlsDownloadOptions {
            concurrency: 1,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap();
    assert_eq!(std::fs::read(&merged).unwrap(), b"AAABBB");
    let log = requests.lock().unwrap().clone();
    assert_eq!(
        log.iter()
            .filter(|entry| entry.as_str() == "/vod/a.ts|true")
            .count(),
        1,
        "resume must reuse the completed first segment"
    );
    assert_eq!(
        log.iter()
            .filter(|entry| entry.as_str() == "/vod/b.ts|true")
            .count(),
        2
    );
    assert_eq!(
        log.iter().filter(|entry| entry.ends_with("|false")).count(),
        1,
        "only the explicit unauthenticated probe may be rejected: {log:?}"
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn authenticated_master_auto_detects_live_and_restores_atomic_timeline() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let playlist_requests = Arc::new(AtomicUsize::new(0));
    let blocked_segment_seen = Arc::new(AtomicBool::new(false));
    let release_blocked_segment = Arc::new((Mutex::new(false), Condvar::new()));
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));

    let server_stop = Arc::clone(&stop);
    let server_playlists = Arc::clone(&playlist_requests);
    let server_seen = Arc::clone(&blocked_segment_seen);
    let server_release = Arc::clone(&release_blocked_segment);
    let server_requests = Arc::clone(&requests);
    let server = thread::spawn(move || {
        while !server_stop.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let end_of_headers = line == "\r\n" || line == "\n";
                        request.push_str(&line);
                        if end_of_headers {
                            break;
                        }
                    }
                }
            }
            // HTTP 客户端可能先建立连接再放弃；空连接不是一次未授权请求。
            if request.is_empty() {
                continue;
            }
            let target = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let path = target.split('?').next().unwrap_or(target);
            let authorized = request.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization")
                        && value.trim() == "Bearer hls-v7-test"
                })
            });
            if let Ok(mut log) = server_requests.lock() {
                log.push(format!("{path}|{authorized}"));
            }
            let (status, body): (u16, &[u8]) = if !authorized {
                (401, b"unauthorized")
            } else if path == "/live.m3u8" {
                (
                    200,
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100000\nlive-video.m3u8\n",
                )
            } else if path == "/live-video.m3u8" {
                let number = server_playlists.fetch_add(1, Ordering::SeqCst);
                if number == 0 {
                    (
                        200,
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1,\nlive/0.ts\n#EXTINF:1,\nlive/1.ts\n",
                    )
                } else {
                    (
                        200,
                        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:1,\nlive/1.ts\n#EXT-X-ENDLIST\n",
                    )
                }
            } else if path == "/live/0.ts" {
                (200, b"LIVE0")
            } else if path == "/live/1.ts" {
                if !server_seen.swap(true, Ordering::SeqCst) {
                    let (lock, wake) = &*server_release;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = wake.wait(released).unwrap();
                    }
                }
                (200, b"LIVE1")
            } else {
                (404, b"not found")
            };
            let header = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = reader.get_mut().write_all(header.as_bytes());
            let _ = reader.get_mut().write_all(body);
        }
    });

    let dir = std::env::temp_dir().join(format!(
        "hls-auth-live-resume-{}-{}",
        std::process::id(),
        port
    ));
    let control = dir.join("control");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&control, "run").unwrap();
    let url = format!("http://127.0.0.1:{port}/live.m3u8");
    let empty_headers = HashMap::new();
    let (status, _) = fetch_hls_bytes(&url, &empty_headers, "").unwrap();
    assert_eq!(status, 401, "the fixture must reject missing credentials");

    let mut headers = HashMap::new();
    headers.insert("Authorization".into(), "Bearer hls-v7-test".into());
    let first_headers = headers.clone();
    let first_dir = dir.clone();
    let first_control = control.clone();
    let first_url = url.clone();
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let first = thread::spawn(move || {
        let _ = started_tx.send(());
        let result = download_hls_with(
            &first_url,
            &first_headers,
            "",
            &first_dir,
            &first_control,
            HlsDownloadOptions {
                concurrency: 1,
                download_subtitles: false,
                ..HlsDownloadOptions::default()
            },
        );
        let _ = done_tx.send(result);
    });
    started_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("live download worker did not start");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !blocked_segment_seen.load(Ordering::SeqCst) {
        match done_rx.try_recv() {
            Ok(result) => panic!("live download exited before the second segment: {result:?}"),
            Err(mpsc::TryRecvError::Disconnected) => {
                panic!("live download result channel disconnected before the second segment")
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        assert!(
            Instant::now() < deadline,
            "server did not receive the second live segment after the first completed"
        );
        thread::sleep(Duration::from_millis(5));
    }
    std::fs::write(&control, "pause").unwrap();
    let (lock, wake) = &*release_blocked_segment;
    *lock.lock().unwrap() = true;
    wake.notify_all();
    let first_result = done_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("paused live download did not finish");
    assert_eq!(first_result.unwrap_err(), "paused");
    first.join().unwrap();

    let checkpoint: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("live_state.json")).unwrap())
            .unwrap();
    assert_eq!(checkpoint["version"].as_u64(), Some(2));
    assert_eq!(checkpoint["segments"].as_array().map(Vec::len), Some(1));

    std::fs::write(&control, "run").unwrap();
    let merged = download_hls_with(
        &url,
        &headers,
        "",
        &dir,
        &control,
        HlsDownloadOptions {
            concurrency: 1,
            download_subtitles: false,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap();
    assert_eq!(std::fs::read(&merged).unwrap(), b"LIVE0LIVE1");
    let log = requests.lock().unwrap().clone();
    assert_eq!(
        log.iter()
            .filter(|entry| entry.as_str() == "/live/0.ts|true")
            .count(),
        1,
        "restored live timeline must not refetch segment zero"
    );
    assert_eq!(
        log.iter()
            .filter(|entry| entry.as_str() == "/live/1.ts|true")
            .count(),
        2
    );
    assert_eq!(
        log.iter().filter(|entry| entry.ends_with("|false")).count(),
        1,
        "only the explicit unauthenticated probe may be rejected: {log:?}"
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn segment_group_commit_vouches_only_for_synced_batches() {
    let root = std::env::temp_dir().join(format!(
        "hls-group-commit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let first = root.join("000000.ts");
    let second = root.join("000001.ts");
    fs::write(&first, b"one").unwrap();
    fs::write(&second, b"two").unwrap();
    let recorded = Mutex::new(Vec::new());
    let record = |paths: &[PathBuf]| -> Result<(), String> {
        recorded.lock().unwrap().extend_from_slice(paths);
        Ok(())
    };
    let completed = Mutex::new(HashSet::from([first.clone(), second.clone()]));
    commit_segment_batch(std::slice::from_ref(&first), &record, &completed).unwrap();
    assert_eq!(*recorded.lock().unwrap(), vec![first.clone()]);
    // A batch that cannot be synced is never recorded and leaves `completed`,
    // so a resumed run downloads it again instead of trusting it.
    let missing = root.join("000002.ts");
    completed.lock().unwrap().insert(missing.clone());
    let batch = vec![second.clone(), missing.clone()];
    assert!(commit_segment_batch(&batch, &record, &completed).is_err());
    assert_eq!(*recorded.lock().unwrap(), vec![first.clone()]);
    let completed = completed.into_inner().unwrap();
    assert!(completed.contains(&first));
    assert!(!completed.contains(&second) && !completed.contains(&missing));
    // An empty batch is a no-op.
    commit_segment_batch(&[], &record, &Mutex::new(HashSet::new())).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn redownloaded_slot_loses_its_old_checkpoint_record() {
    let root = std::env::temp_dir().join(format!(
        "hls-forget-slot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let mut vod = VodCheckpoint::load(&root);
    vod.remember(3, "identity", 10);
    assert!(vod.can_reuse(3, "identity", 10));
    assert!(vod.forget(3));
    assert!(!vod.forget(3));
    assert!(!vod.can_reuse(3, "identity", 10));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn vod_identity_skips_matching_and_rejects_mismatch() {
    let dir = std::env::temp_dir().join(format!("hls-vod-id-{}", std::process::id()));
    let seg_dir = dir.join("segments");
    std::fs::create_dir_all(&seg_dir).unwrap();
    std::fs::write(seg_dir.join("000000.ts"), b"AAA").unwrap();
    let segment = Segment {
        uri: "https://cdn.test/a.ts?token=old".into(),
        media_sequence: 0,
        part_index: None,
        key: None,
        init_map: None,
        gap: false,
        duration: 1.0,
        discontinuity: false,
        discontinuity_sequence: 0,
        byterange: None,
        is_part: false,
        is_ad: false,
        program_date_time: None,
    };
    let identity = vod_segment_identity(&segment, 0, None, None);
    let legacy = crate::crypto_lite::sha256_hex(
        serde_json::json!({
            "discontinuity": false, "duration": 1.0, "init": "/", "key": "/",
            "key_method": null, "iv": null, "part_index": null, "range": null,
            "sequence": 0, "url": "/a.ts"
        })
        .to_string()
        .as_bytes(),
    );
    std::fs::write(
        dir.join("vod_segments.json"),
        serde_json::json!({
            "version": 1,
            "segments": {
                "0": {"identity": identity, "size": 3},
                "1": {"identity": legacy, "size": 3}
            }
        })
        .to_string(),
    )
    .unwrap();
    let vod = VodCheckpoint::load(&dir);
    let path = resume_segment_path(&seg_dir, 0, &segment.uri).unwrap();
    assert!(vod.can_reuse(0, &identity, file_len(&path)));
    assert!(!vod.can_reuse(1, &identity, 3));
    for uri in [
        "https://cdn.test/a.ts?token=new",
        "HTTPS://CDN.TEST:443/a.ts?token=new",
    ] {
        let mut refreshed = segment.clone();
        refreshed.uri = uri.into();
        let refreshed = vod_segment_identity(&refreshed, 0, None, None);
        assert!(vod.can_reuse(0, &refreshed, 3), "{uri}");
    }
    for uri in [
        "https://other.test/a.ts?token=new",
        "http://cdn.test/a.ts?token=new",
        "https://cdn.test:8443/a.ts?token=new",
    ] {
        let mut refreshed = segment.clone();
        refreshed.uri = uri.into();
        let refreshed = vod_segment_identity(&refreshed, 0, None, None);
        assert!(!vod.can_reuse(0, &refreshed, 3), "{uri}");
        assert!(!vod.can_reuse(1, &refreshed, 3), "{uri}");
    }
    let other = vod_segment_identity(
        &Segment {
            uri: "https://cdn.test/b.ts".into(),
            media_sequence: 0,
            part_index: None,
            key: None,
            init_map: None,
            gap: false,
            duration: 1.0,
            discontinuity: false,
            discontinuity_sequence: 0,
            byterange: None,
            is_part: false,
            is_ad: false,
            program_date_time: None,
        },
        0,
        None,
        None,
    );
    assert!(!vod.can_reuse(0, &other, 3));
    assert_eq!(
        stable_media_url("https://cdn.test/a.ts?token=new&keep=1"),
        "https://cdn.test/a.ts?keep=1"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stable_media_url_normalizes_origins_without_changing_query_policy() {
    for (url, expected) in [
        (
            "HTTPS://CDN.TEST:443/a.ts?token=old&keep=1#part",
            "https://cdn.test/a.ts?keep=1",
        ),
        ("HTTP://CDN.TEST:80", "http://cdn.test/"),
        (
            "https://cdn.test:8443/a.ts?sig=old&b=2&a=1",
            "https://cdn.test:8443/a.ts?a=1&b=2",
        ),
        (
            "https://[2001:DB8::1]:443/a.ts?expires=1",
            "https://[2001:db8::1]/a.ts",
        ),
        ("relative.ts?token=old&keep=1", "relative.ts?keep=1"),
        ("", "/"),
    ] {
        assert_eq!(stable_media_url(url), expected, "{url}");
    }
}

#[test]
fn vod_resume_never_reuses_a_segment_with_no_checkpoint_record() {
    // A run killed between `fs::write(output, ..)` and `vod.save(...)`
    // leaves a complete-looking file behind with nothing vouching for it,
    // and slot numbers are reused across playlists.  Reusing such a file
    // silent-splices stale or truncated bytes into the output, so the
    // checkpoint must fail closed.
    let dir = std::env::temp_dir().join(format!("hls-vod-norecord-{}", std::process::id()));
    let seg_dir = dir.join("segments");
    std::fs::create_dir_all(&seg_dir).unwrap();
    std::fs::write(seg_dir.join("000000.ts"), b"AAA").unwrap();
    let segment = Segment {
        uri: "https://cdn.test/a.ts?token=old".into(),
        media_sequence: 0,
        part_index: None,
        key: None,
        init_map: None,
        gap: false,
        duration: 1.0,
        discontinuity: false,
        discontinuity_sequence: 0,
        byterange: None,
        is_part: false,
        is_ad: false,
        program_date_time: None,
    };
    let identity = vod_segment_identity(&segment, 0, None, None);

    // No vod_segments.json at all: the file on disk proves nothing.
    let vod = VodCheckpoint::load(&dir);
    let path = resume_segment_path(&seg_dir, 0, &segment.uri).unwrap();
    assert!(!vod.can_reuse(0, &identity, file_len(&path)));
    assert!(!vod.has_slot(0));
    // prepare_segments therefore has to drop it and re-download.
    assert!(resume_segment_path(&seg_dir, 0, &segment.uri).is_some());

    // A record that does not match is still refused.
    std::fs::write(
        dir.join("vod_segments.json"),
        serde_json::json!({
            "version": 1,
            "segments": {"0": {"identity": "some-other-segment", "size": 3}}
        })
        .to_string(),
    )
    .unwrap();
    let vod = VodCheckpoint::load(&dir);
    assert!(vod.has_slot(0));
    assert!(!vod.can_reuse(0, &identity, file_len(&path)));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cue_out_span_is_marked_and_filtered() {
    let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nmedia0.ts\n#EXT-X-CUE-OUT:30\n#EXTINF:4,\nads/preroll.ts\n#EXTINF:4,\nad_1.ts\n#EXT-X-CUE-IN\n#EXTINF:4,\nmedia1.ts\n#EXT-X-ENDLIST\n";
    let mut playlist = parse_playlist(text, "https://cdn.test/index.m3u8").unwrap();
    assert!(playlist.segments[1].is_ad);
    assert!(playlist.segments[2].is_ad);
    assert!(!playlist.segments[0].is_ad);
    assert!(!playlist.segments[3].is_ad);
    apply_ad_policy(&mut playlist, true);
    assert_eq!(playlist.segments.len(), 2);
    assert!(playlist.segments[1].discontinuity);
    assert_eq!(playlist.segments[1].uri, "https://cdn.test/media1.ts");
}

#[test]
fn live_subtitles_merge_sidecar_cues() {
    let dir = std::env::temp_dir().join(format!("hls-live-sub-{}", std::process::id()));
    let cache = dir.join("live-subtitles").join("en");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(
        cache.join("00000000.vtt"),
        "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\none\n",
    )
    .unwrap();
    std::fs::write(
        cache.join("00000001.vtt"),
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\ntwo\n",
    )
    .unwrap();
    let session = LiveSubSession {
        tracks: vec![LiveSubTrack {
            key: "en".into(),
            language: "en".into(),
            name: "English".into(),
            uri: "https://cdn.test/en.m3u8".into(),
            seen: BTreeSet::new(),
            count: 2,
            segments: Vec::new(),
            discontinuity_sequence: None,
            pending_discontinuity: None,
            map_cache: HashMap::new(),
        }],
    };
    let published = session.publish(&dir, Some(0));
    assert_eq!(published.len(), 1);
    let text = std::fs::read_to_string(&published[0]).unwrap();
    assert!(has_cues(&text));
    assert!(text.contains("one"));
    assert!(text.contains("two"));
    assert!(dir.join("subs").join("en.srt").is_file());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn live_subtitle_webvtt_url_is_captured_once() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let body = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\ncue\n";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    let dir = std::env::temp_dir().join(format!("hls-live-vtt-{}", std::process::id()));
    let control = dir.join("control");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&control, "run").unwrap();
    let mut session = LiveSubSession {
        tracks: vec![LiveSubTrack {
            key: "en".into(),
            language: "en".into(),
            name: "English".into(),
            uri: format!("http://127.0.0.1:{port}/en.vtt"),
            seen: BTreeSet::new(),
            count: 0,
            segments: Vec::new(),
            discontinuity_sequence: None,
            pending_discontinuity: None,
            map_cache: HashMap::new(),
        }],
    };
    session.capture(&HashMap::new(), "", &dir, &control);
    session.capture(&HashMap::new(), "", &dir, &control);
    assert_eq!(session.tracks[0].count, 1);
    let published = session.publish(&dir, Some(0));
    assert_eq!(published.len(), 1);
    assert!(std::fs::read_to_string(&published[0])
        .unwrap()
        .contains("cue"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn ll_hls_tracks_sequence_parts_keys_maps_and_gaps() {
    let playlist = parse_playlist(
        "#EXTM3U\n\
         #EXT-X-MEDIA-SEQUENCE:40\n\
         #EXT-X-SKIP:SKIPPED-SEGMENTS=2\n\
         #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,HOLD-BACK=3\n\
         #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"4@0\"\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"key-a.bin\",IV=0x1\n\
         #EXT-X-PART:DURATION=0.5,URI=\"media.mp4\",BYTERANGE=\"3@4\"\n\
         #EXT-X-PART:DURATION=0.5,URI=\"media.mp4\",BYTERANGE=\"3\"\n\
         #EXT-X-KEY:METHOD=NONE\n\
         #EXTINF:1,\n\
         media.mp4\n\
         #EXT-X-GAP\n\
         #EXTINF:1,\n\
         gap.mp4\n",
        "https://cdn.test/index.m3u8",
    )
    .unwrap();
    assert!(playlist.can_block_reload);
    assert_eq!(playlist.skipped_segments, 2);
    assert_eq!(playlist.map_byterange, Some((0, 4)));
    assert_eq!(playlist.segments.len(), 4);
    assert_eq!(playlist.segments[0].media_sequence, 42);
    assert_eq!(playlist.segments[0].part_index, Some(0));
    assert_eq!(playlist.segments[0].byterange, Some((4, 3)));
    assert!(playlist.segments[0].key.is_some());
    assert_eq!(playlist.segments[1].part_index, Some(1));
    assert_eq!(playlist.segments[1].byterange, Some((7, 3)));
    assert_eq!(playlist.segments[2].media_sequence, 42);
    assert!(playlist.segments[2].part_index.is_none());
    assert!(playlist.segments[2].key.is_none());
    assert_eq!(playlist.segments[3].media_sequence, 43);
    assert!(playlist.segments[3].gap);

    let pending = pending_segments(&playlist, &[]);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].uri, "https://cdn.test/media.mp4");
    assert!(pending[0].part_index.is_none());
}

#[test]
fn segment_identity_includes_sequence_part_range_and_stable_url() {
    let mut first = Segment {
        uri: "https://cdn.test/media.mp4?token=old&keep=1".into(),
        media_sequence: 7,
        part_index: Some(0),
        key: None,
        init_map: None,
        gap: false,
        duration: 0.5,
        discontinuity: false,
        discontinuity_sequence: 0,
        byterange: Some((4, 3)),
        is_part: true,
        is_ad: false,
        program_date_time: None,
    };
    let second = Segment {
        part_index: Some(1),
        ..first.clone()
    };
    assert_ne!(segment_identity(&first), segment_identity(&second));
    first.media_sequence += 1;
    assert_ne!(segment_identity(&first), segment_identity(&second));
    first.media_sequence = second.media_sequence;
    first.byterange = Some((7, 3));
    assert_ne!(segment_identity(&first), segment_identity(&second));
    first.byterange = second.byterange;
    first.part_index = second.part_index;
    first.uri = second.uri.replace("old", "new");
    assert_eq!(segment_identity(&first), segment_identity(&second));
}

#[test]
fn live_state_v2_is_atomic_and_invalid_state_is_discarded() {
    let dir = std::env::temp_dir().join(format!("hls-live-state-{}", std::process::id()));
    let seg_dir = dir.join("segments");
    std::fs::create_dir_all(&seg_dir).unwrap();
    let segment_path = seg_dir.join("000000.ts");
    std::fs::write(&segment_path, b"segment").unwrap();
    let state_path = dir.join("live_state.json");
    let timeline = LiveTimeline {
        entries: vec![TimelineEntry {
            identity: "identity".into(),
            uri: String::new(),
            media_sequence: 9,
            part_index: Some(0),
            path: segment_path,
            duration: 0.5,
            discontinuity: false,
            init_map_path: None,
        }],
        next_slot: 1,
        ..Default::default()
    };
    timeline.save(&state_path).unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(
        value.get("version").and_then(|value| value.as_u64()),
        Some(2)
    );
    assert_eq!(LiveTimeline::load(&dir).entries.len(), 1);

    std::fs::write(&state_path, b"{\"version\":2,\"segments\":").unwrap();
    assert!(LiveTimeline::load(&dir).entries.is_empty());
    assert!(!dir.join(".live_state.json.tmp").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn blocking_reload_requests_next_media_position() {
    let mut previous = parse_playlist(
        "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\"\n#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n",
        "https://cdn.test/live.m3u8?token=keep",
    )
    .unwrap();
    assert_eq!(
        blocking_reload_url(
            "https://cdn.test/live.m3u8?token=keep&_HLS_msn=old",
            &previous
        ),
        "https://cdn.test/live.m3u8?token=keep&_HLS_msn=10&_HLS_part=2"
    );
    previous.segments[1].part_index = None;
    assert_eq!(
        blocking_reload_url("https://cdn.test/live.m3u8?token=keep", &previous),
        "https://cdn.test/live.m3u8?token=keep&_HLS_msn=11"
    );
}

#[test]
fn extension_sanitizes_invalid_or_ads_suffixes_to_bin() {
    assert_eq!(extension("https://cdn.test/seg-1.ts?sig=1"), "ts");
    assert_eq!(extension("https://cdn.test/seg-1.m4s#frag"), "m4s");
    assert_eq!(extension("https://cdn.test/img.jpg:large"), "bin");
    assert_eq!(extension("https://cdn.test/seg.ts;v=1"), "bin");
    assert_eq!(extension("https://cdn.test/seg.mp4%20"), "bin");
    assert_eq!(
        extension("https://cdn.test/seg.verylongextensionname"),
        "bin"
    );
}

#[test]
fn live_subtitle_key_disambiguates_same_language_tracks_and_capture_skips_gap_with_byterange() {
    let track_a = Rendition {
        kind: "SUBTITLES".into(),
        group_id: "subs".into(),
        name: "English CC".into(),
        language: "en".into(),
        uri: Some("https://cdn.test/subs/en-cc.m3u8?token=a".into()),
        default: true,
        autoselect: true,
    };
    let track_b = Rendition {
        kind: "SUBTITLES".into(),
        group_id: "subs".into(),
        name: "English Forced".into(),
        language: "en".into(),
        uri: Some("https://cdn.test/subs/en-forced.m3u8?token=b".into()),
        default: false,
        autoselect: false,
    };
    assert_ne!(live_subtitle_key(&track_a), live_subtitle_key(&track_b));
    // Rotating auth query must keep the same stable key.
    let track_a_rotated = Rendition {
        uri: Some("https://cdn.test/subs/en-cc.m3u8?token=fresh".into()),
        ..track_a.clone()
    };
    assert_eq!(
        live_subtitle_key(&track_a),
        live_subtitle_key(&track_a_rotated)
    );

    let payload = concat!(
        "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nFirst\n\n",
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nSecond\n"
    );
    let split = payload.find("WEBVTT\n\n00:00:01").unwrap();
    let playlist_body = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n\
         #EXT-X-GAP\n#EXTINF:1.0,\ngap.vtt\n\
         #EXTINF:1.0,\n#EXT-X-BYTERANGE:{split}@0\nbundle.vtt\n\
         #EXTINF:1.0,\n#EXT-X-BYTERANGE:{}@{split}\nbundle.vtt\n",
        payload.len() - split
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let playlist_bytes = playlist_body.into_bytes();
    let bundle_bytes = payload.as_bytes().to_vec();
    let handle = std::thread::spawn(move || {
        use std::io::{Read, Write};
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if path == "/sub.m3u8" {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    playlist_bytes.len()
                );
                let _ = stream.write_all(&playlist_bytes);
            } else if path == "/bundle.vtt" {
                let range = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("range")
                        .then(|| v.trim().strip_prefix("bytes="))
                        .flatten()
                });
                if let Some((start, end)) = range.and_then(|r| {
                    let (a, b) = r.split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                }) {
                    let slice = &bundle_bytes[start..=end.min(bundle_bytes.len() - 1)];
                    let _ = write!(
                        stream,
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        start + slice.len() - 1,
                        bundle_bytes.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(slice);
                } else {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bundle_bytes.len()
                    );
                    let _ = stream.write_all(&bundle_bytes);
                }
            }
        }
    });
    let base = format!("http://{addr}");
    let root = std::env::temp_dir().join(format!("hls-live-sub-gap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut session = LiveSubSession::load(
        &root,
        &[Rendition {
            kind: "SUBTITLES".into(),
            group_id: "s".into(),
            name: "English".into(),
            language: "en".into(),
            uri: Some(format!("{base}/sub.m3u8")),
            default: true,
            autoselect: true,
        }],
    );
    session.capture(&HashMap::new(), "", &root, &control);
    let _ = handle.join();
    assert_eq!(
        session.tracks[0].count, 2,
        "must capture both byteranges and skip gap"
    );
    let published = session.publish(&root, Some(0));
    assert_eq!(published.len(), 1);
    let merged = fs::read_to_string(&published[0]).unwrap();
    assert!(
        merged.contains("First") && merged.contains("Second"),
        "{merged}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn hls_download_options_default_enables_ts_to_mp4_remux() {
    assert!(HlsDownloadOptions::default().remux_ts_to_mp4);
}

#[test]
fn select_audio_track_preserves_embedded_default_audio_over_external_commentary() {
    let master = concat!(
        "#EXTM3U\n",
        "#EXT-X-VERSION:4\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Original\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Commentary\",LANGUAGE=\"en\",DEFAULT=NO,AUTOSELECT=NO,URI=\"commentary.m3u8\"\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080,AUDIO=\"aud\"\n",
        "video.m3u8\n",
    );
    let playlist = parse_playlist(master, "https://cdn.example.test/master.m3u8").unwrap();
    let variant = select_variant_for(&playlist, 0, 0, "").unwrap();

    let default_track = select_audio_track(&playlist, variant, "").unwrap();
    assert_eq!(default_track.name, "Original");
    assert!(
        default_track.uri.is_none(),
        "embedded DEFAULT=YES audio must keep uri=None so muxing retains 0:a:0"
    );

    let commentary_track = select_audio_track(&playlist, variant, "Commentary").unwrap();
    assert_eq!(commentary_track.name, "Commentary");
    assert_eq!(
        commentary_track.uri.as_deref(),
        Some("https://cdn.example.test/commentary.m3u8")
    );

    let explicit_original = select_audio_track(&playlist, variant, "Original").unwrap();
    assert_eq!(explicit_original.name, "Original");
    assert!(explicit_original.uri.is_none());

    let choices = audio_choices(&playlist);
    assert_eq!(choices.len(), 2);
    assert!(choices.iter().any(|c| c.name == "Original"));
    assert!(choices.iter().any(|c| c.name == "Commentary"));

    let reordered = concat!(
        "#EXTM3U\n",
        "#EXT-X-VERSION:4\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Commentary\",LANGUAGE=\"en\",DEFAULT=NO,AUTOSELECT=NO,URI=\"commentary.m3u8\"\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Original\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080,AUDIO=\"aud\"\n",
        "video.m3u8\n",
    );
    let reordered_pl = parse_playlist(reordered, "https://cdn.example.test/master.m3u8").unwrap();
    let reordered_var = select_variant_for(&reordered_pl, 0, 0, "").unwrap();
    let lang_match = select_audio_track(&reordered_pl, reordered_var, "en").unwrap();
    assert_eq!(
        lang_match.name, "Original",
        "DEFAULT=YES must win language ties even when listed after DEFAULT=NO"
    );

    let embedded_only = concat!(
        "#EXTM3U\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Main\",LANGUAGE=\"en\",DEFAULT=YES\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,AUDIO=\"aud\"\n",
        "video.m3u8\n",
    );
    let embedded_only_pl =
        parse_playlist(embedded_only, "https://cdn.example.test/master.m3u8").unwrap();
    assert!(audio_choices(&embedded_only_pl).is_empty());
}

#[test]
fn ll_hls_parts_do_not_consume_parent_discontinuity_daterange_gap_or_byterange() {
    let m3u8 = concat!(
        "#EXTM3U\n",
        "#EXT-X-MEDIA-SEQUENCE:20\n",
        "#EXT-X-PART-INF:PART-TARGET=0.5\n",
        "#EXT-X-DISCONTINUITY\n",
        "#EXT-X-DATERANGE:ID=\"ad-break\",DURATION=1.0,SCTE35-OUT=0xFC3011\n",
        "#EXT-X-GAP\n",
        "#EXT-X-BYTERANGE:120@40\n",
        "#EXT-X-PART:DURATION=0.5,URI=\"p0.m4s\"\n",
        "#EXT-X-PART:DURATION=0.5,URI=\"p1.m4s\"\n",
        "#EXTINF:1.0,\n",
        "seg20.m4s\n",
        "#EXTINF:1.0,\n",
        "seg21.m4s\n",
    );
    let parsed = parse_playlist(m3u8, "https://cdn.test/live.m3u8").unwrap();
    assert_eq!(parsed.segments.len(), 4);
    let p0 = &parsed.segments[0];
    let p1 = &parsed.segments[1];
    let seg20 = &parsed.segments[2];
    let seg21 = &parsed.segments[3];

    assert!(p0.is_part && p0.discontinuity && p0.is_ad && p0.gap && p0.byterange.is_none());
    assert!(p1.is_part && !p1.discontinuity && p1.is_ad && p1.gap && p1.byterange.is_none());
    assert!(!seg20.is_part);
    assert!(
        seg20.discontinuity,
        "parent segment must retain discontinuity"
    );
    assert!(
        seg20.is_ad,
        "parent segment starts inside the daterange ad break"
    );
    assert!(seg20.gap, "parent segment must retain pending gap");
    assert_eq!(seg20.byterange, Some((40, 120)));

    assert!(!seg21.discontinuity && !seg21.is_ad && !seg21.gap && seg21.byterange.is_none());
}

#[test]
fn ll_hls_blocking_reload_uses_unfiltered_ad_tail_and_propagates_controls() {
    let mut with_tail_ads = parse_playlist(
        concat!(
            "#EXTM3U\n",
            "#EXT-X-MEDIA-SEQUENCE:10\n",
            "#EXT-X-PART-INF:PART-TARGET=0.5\n",
            "#EXTINF:1.0,\n",
            "main10.m4s\n",
            "#EXT-X-CUE-OUT:10\n",
            "#EXT-X-PART:DURATION=0.5,URI=\"ad11.0.m4s\"\n",
            "#EXT-X-PART:DURATION=0.5,URI=\"ad11.1.m4s\"\n",
        ),
        "https://cdn.test/live.m3u8",
    )
    .unwrap();
    apply_ad_policy(&mut with_tail_ads, true);
    assert_eq!(with_tail_ads.segments.len(), 1);
    assert_eq!(
        blocking_reload_url("https://cdn.test/live.m3u8", &with_tail_ads),
        "https://cdn.test/live.m3u8?_HLS_msn=11&_HLS_part=2"
    );

    let root = std::env::temp_dir().join(format!(
        "hls-reload-control-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    for (word, expected) in [
        ("pause", "paused"),
        ("cancel", "canceled"),
        ("finish", "finish"),
    ] {
        fs::write(&control, word).unwrap();
        assert_eq!(
            reload_playlist(
                "http://127.0.0.1:1/live.m3u8",
                &HashMap::new(),
                "",
                &with_tail_ads,
                &control,
                RetryPolicy::exponential(std::time::Duration::from_millis(250), 2),
            )
            .unwrap_err(),
            expected
        );
        assert_eq!(wait_with_control(&control, 5.0).unwrap_err(), expected);
    }

    // Server ignoring _HLS_msn and returning unchanged tail must sleep bounded poll interval instead of tight-spinning.
    let spin_dir = root.join("spin");
    fs::create_dir_all(&spin_dir).unwrap();
    let spin_control = spin_dir.join("control");
    fs::write(&spin_control, "run").unwrap();
    let finish_ctrl = spin_control.clone();
    let reload_hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&reload_hits);
    let spin_origin = super::super::harness::serve_dynamic(Arc::new(move |path, _| match path {
        "/live.m3u8" => {
            let n = server_hits.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= 3 {
                let _ = fs::write(&finish_ctrl, "finish");
            }
            Some(
                b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:1.0,\ns5.ts\n"
                    .to_vec(),
            )
        }
        "/s5.ts" => Some(b"SEG5".to_vec()),
        _ => None,
    }));
    let started = Instant::now();
    let out = download_hls_with(
        &format!("{}/live.m3u8", spin_origin.base),
        &HashMap::new(),
        "",
        &spin_dir,
        &spin_control,
        HlsDownloadOptions {
            live: true,
            download_subtitles: false,
            remux_ts_to_mp4: false,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(350),
        "unchanged LL-HLS reload tail must sleep bounded poll interval, elapsed={:?}",
        started.elapsed()
    );
    assert_eq!(fs::read(&out).unwrap(), b"SEG5");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_hls_finish_publishes_recorded_segments_and_handles_empty_or_silent_audio() {
    let root = std::env::temp_dir().join(format!(
        "hls-live-finish-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");

    // 0 segments recorded when finish is already set -> clean Chinese error.
    let empty_dir = root.join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    fs::write(&control, "finish").unwrap();
    let empty_origin = super::super::harness::serve_files(HashMap::from([(
        "/live.m3u8".into(),
        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ns0.ts\n".to_vec(),
    )]));
    let err = download_hls_with(
        &format!("{}/live.m3u8", empty_origin.base),
        &HashMap::new(),
        "",
        &empty_dir,
        &control,
        HlsDownloadOptions {
            live: true,
            remux_ts_to_mp4: false,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(err, "未录制到任何直播分片");

    // Live video + silent/unready external audio finishes cleanly when finish is requested.
    let rec_dir = root.join("recorded");
    fs::create_dir_all(&rec_dir).unwrap();
    let rec_control = rec_dir.join("control");
    fs::write(&rec_control, "run").unwrap();
    let signal_control = rec_control.clone();
    let origin = super::super::harness::serve_dynamic(Arc::new(move |path, hit| {
        match path {
        "/master.m3u8" => Some(
            b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,AUDIO=\"a\"\nvideo.m3u8\n".to_vec(),
        ),
        "/video.m3u8" => {
            if hit >= 2 {
                let _ = fs::write(&signal_control, "finish");
            }
            Some(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2,\nv0.ts\n".to_vec())
        }
        "/audio.m3u8" => {
            // Valid live audio playlist whose segments are still GAP / not yet available.
            Some(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-GAP\n#EXTINF:2,\na0.ts\n".to_vec())
        }
        "/v0.ts" => Some(b"LIVE-VIDEO-BYTES".to_vec()),
        _ => None,
    }
    }));
    let out = download_hls_with(
        &format!("{}/master.m3u8", origin.base),
        &HashMap::new(),
        "",
        &rec_dir,
        &rec_control,
        HlsDownloadOptions {
            live: true,
            download_subtitles: false,
            remux_ts_to_mp4: false,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(&out).unwrap(), b"LIVE-VIDEO-BYTES");
    assert!(!rec_dir.join("audio").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn vod_cancel_overrides_paused_worker_error() {
    let root = std::env::temp_dir().join(format!(
        "hls-vod-cancel-prio-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("segments")).unwrap();
    let control = root.join("control");
    fs::write(&control, "pause").unwrap();
    let control_for_server = control.clone();
    let origin = super::super::harness::serve_dynamic(Arc::new(move |_, _| {
        let _ = fs::write(&control_for_server, "cancel");
        Some(b"DATA".to_vec())
    }));
    let seg = Segment {
        uri: format!("{}/s0.ts", origin.base),
        media_sequence: 0,
        part_index: None,
        key: None,
        init_map: None,
        gap: false,
        duration: 2.0,
        discontinuity: false,
        discontinuity_sequence: 0,
        byterange: None,
        is_part: false,
        is_ad: false,
        program_date_time: None,
    };
    let prepared = vec![PreparedSegment {
        identity: segment_identity(&seg),
        timeline_sequence: 0,
        segment: seg,
        slot: 0,
        path: root.join("segments/000000.ts"),
        init_map_path: None,
        key_bytes: None,
        needs_download: true,
    }];
    fs::write(&control, "cancel").unwrap();
    let (_, _, err) = download_prepared_segments(
        &prepared,
        &[],
        &HashMap::new(),
        "",
        &control,
        1,
        None,
        &|_| {},
        None,
        RetryPolicy::vod(),
    );
    assert_eq!(err.as_deref(), Some("canceled"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn aes_key_caches_by_uri_retries_transient_only_and_skips_completed_vod_segments() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    let server = std::thread::spawn(move || {
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            server_hits.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy")
                    .unwrap();
            } else {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\n0123456789abcdef")
                    .unwrap();
            }
        }
    });

    let root = std::env::temp_dir().join(format!(
        "hls-key-cache-resume-{}-{}",
        std::process::id(),
        addr.port()
    ));
    fs::create_dir_all(root.join("segments")).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let key_iv1 = MediaKey {
        method: "AES-128".into(),
        uri: format!("http://{addr}/aes.key"),
        iv: Some([1; 16]),
    };
    let key_iv2 = MediaKey {
        method: "AES-128".into(),
        uri: format!("http://{addr}/aes.key"),
        iv: Some([2; 16]),
    };
    let mut cache = HashMap::new();
    let bytes1 = load_key(&key_iv1, &HashMap::new(), "", &control, &mut cache).unwrap();
    let bytes2 = load_key(&key_iv2, &HashMap::new(), "", &control, &mut cache).unwrap();
    server.join().unwrap();
    assert_eq!(bytes1, b"0123456789abcdef");
    assert_eq!(bytes2, b"0123456789abcdef");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "second IV must hit URI cache"
    );

    // Resumed VOD segment already on disk must not fetch an expired/dead key server.
    let dead_key_seg = Segment {
        uri: "https://cdn.test/seg0.ts".into(),
        media_sequence: 0,
        part_index: None,
        key: Some(MediaKey {
            method: "AES-128".into(),
            uri: "http://127.0.0.1:1/expired.key".into(),
            iv: Some([0; 16]),
        }),
        init_map: None,
        gap: false,
        duration: 2.0,
        discontinuity: false,
        discontinuity_sequence: 0,
        byterange: None,
        is_part: false,
        is_ad: false,
        program_date_time: None,
    };
    let existing = root.join("segments/000000.ts");
    fs::write(&existing, b"DECRYPTED").unwrap();
    let mut vod = VodCheckpoint::load(&root);
    vod.remember(0, &segment_identity(&dead_key_seg), 9);
    let prepared = prepare_segments(
        vec![dead_key_seg],
        &HashMap::new(),
        "",
        &root,
        &control,
        false,
        0,
        &vod,
        &mut 0,
        &mut HashMap::new(),
        &mut HashMap::new(),
    )
    .unwrap();
    assert_eq!(prepared.len(), 1);
    assert!(!prepared[0].needs_download);
    assert!(prepared[0].key_bytes.is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn hls_key_and_segment_retry_backoff_propagate_finish_control() {
    let root = std::env::temp_dir().join(format!(
        "hls-finish-backoff-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let key_control = control.clone();
    let key_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let key_addr = key_listener.local_addr().unwrap();
    let key_server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = key_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = fs::write(&key_control, "finish");
        }
    });
    let media_key = MediaKey {
        method: "AES-128".into(),
        uri: format!("http://127.0.0.1:{}/live.key", key_addr.port()),
        iv: Some([0; 16]),
    };
    let key_err = load_key(
        &media_key,
        &HashMap::new(),
        "",
        &control,
        &mut HashMap::new(),
    )
    .unwrap_err();
    key_server.join().unwrap();
    assert_eq!(key_err, "finish");

    fs::write(&control, "run").unwrap();
    let seg_control = control.clone();
    let seg_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let seg_addr = seg_listener.local_addr().unwrap();
    let seg_server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = seg_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = fs::write(&seg_control, "finish");
        }
    });
    let seg = Segment {
        uri: format!("http://127.0.0.1:{}/seg0.ts", seg_addr.port()),
        media_sequence: 0,
        part_index: None,
        key: None,
        init_map: None,
        gap: false,
        duration: 2.0,
        discontinuity: false,
        discontinuity_sequence: 0,
        byterange: None,
        is_part: false,
        is_ad: false,
        program_date_time: None,
    };
    let seg_err = download_segment(
        &seg,
        &HashMap::new(),
        "",
        &root.join("seg0.ts"),
        &control,
        None,
        None,
        0,
        true,
        RetryPolicy::vod(),
    )
    .map_err(String::from)
    .unwrap_err();
    seg_server.join().unwrap();
    assert_eq!(seg_err, "finish");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn stopped_live_hls_writes_endlist_to_final_playlist_while_keeping_pause_open() {
    let root = std::env::temp_dir().join(format!(
        "hls-g3-1-endlist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let ctrl = control.clone();
    let mode = Arc::new(AtomicUsize::new(0));
    let server_mode = Arc::clone(&mode);
    let origin = super::super::harness::serve_dynamic(Arc::new(move |path, _| match path {
        "/live.m3u8" => {
            let step = server_mode.fetch_add(1, Ordering::SeqCst);
            if step == 1 {
                let _ = fs::write(&ctrl, "pause");
            } else if step >= 2 {
                let _ = fs::write(&ctrl, "finish");
            }
            // User stop controls still win if the response changes playlist type.
            if step >= 1 {
                return Some(b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nlive.m3u8\n".to_vec());
            }
            Some(
                b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1.0,\ns0.ts\n"
                    .to_vec(),
            )
        }
        "/s0.ts" => Some(b"LIVE-SEG-0".to_vec()),
        _ => None,
    }));

    let paused = download_hls_with(
        &format!("{}/live.m3u8", origin.base),
        &HashMap::new(),
        "",
        &root,
        &control,
        HlsDownloadOptions {
            live: true,
            download_subtitles: false,
            remux_ts_to_mp4: false,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(paused, "paused");
    let paused_playlist = fs::read_to_string(root.join("local.m3u8")).unwrap();
    assert!(paused_playlist.contains("#EXT-X-PLAYLIST-TYPE:EVENT"));
    assert!(!paused_playlist.contains("#EXT-X-ENDLIST"));

    fs::write(&control, "run").unwrap();
    let out = download_hls_with(
        &format!("{}/live.m3u8", origin.base),
        &HashMap::new(),
        "",
        &root,
        &control,
        HlsDownloadOptions {
            live: true,
            download_subtitles: false,
            remux_ts_to_mp4: false,
            ..HlsDownloadOptions::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(&out).unwrap(), b"LIVE-SEG-0");
    let final_playlist = fs::read_to_string(root.join("local.m3u8")).unwrap();
    assert!(final_playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(final_playlist.contains("#EXT-X-ENDLIST"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_audio_recorder_finish_aborts_blocking_ll_hls_reload_and_honors_parent_control() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    // 1. Graceful finish wakes an in-flight 30s LL-HLS blocking reload immediately and finalizes recorded audio.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(&mut stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let target = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            drop(reader);
            if target.contains("_HLS_msn=") {
                let _ = blocked_tx.send(());
                // Hold LL-HLS blocking reload open until test finishes!
                let _ = release_rx.recv_timeout(Duration::from_secs(30));
                break;
            } else if target.starts_with("/audio.m3u8") {
                let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\na0.ts\n";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
            } else if target == "/a0.ts" {
                let body = b"AUDIO-SEG-0";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
            }
        }
    });

    let root = std::env::temp_dir().join(format!(
        "hls-g3-2-audio-finish-{}-{}",
        std::process::id(),
        addr.port()
    ));
    fs::create_dir_all(&root).unwrap();
    let parent_control = root.join("control");
    fs::write(&parent_control, "run").unwrap();
    let mut recorder = LiveAudioRecorder::start_with_parent(
        &format!("http://{addr}/audio.m3u8"),
        &HashMap::new(),
        "hls-downloader://direct-proxy",
        &root,
        &parent_control,
        true,
        8,
    );
    blocked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("audio worker must enter LL-HLS blocking reload");
    let started = Instant::now();
    let merged = recorder
        .finish()
        .unwrap()
        .expect("recorded audio must publish");
    let elapsed = started.elapsed();
    let _ = release_tx.send(());
    server.join().unwrap();
    assert!(
        elapsed < Duration::from_secs(3),
        "LiveAudioRecorder::finish stalled on LL-HLS blocking reload: {elapsed:?}"
    );
    assert!(merged.is_file());
    let audio_playlist = fs::read_to_string(root.join("audio/local.m3u8")).unwrap();
    assert!(audio_playlist.contains("#EXT-X-ENDLIST"));

    // 2. While finish() waits on a slow worker (e.g. in-progress remux while `finishing == true`),
    //    parent "pause" and "cancel" clear `finishing`, propagate `parent_word` to `audio.control`,
    //    and join the worker once it exits.
    for (parent_word, expected_err) in [("pause", "paused"), ("cancel", "canceled")] {
        let sub = root.join(parent_word);
        fs::create_dir_all(&sub).unwrap();
        let p_ctrl = sub.join("control");
        let a_ctrl = sub.join("audio.control");
        fs::write(&p_ctrl, "run").unwrap();
        fs::write(&a_ctrl, "run").unwrap();
        let finishing = Arc::new(AtomicBool::new(false));
        let worker_finishing = Arc::clone(&finishing);
        let worker_a_ctrl = a_ctrl.clone();
        let trigger_ctrl = p_ctrl.clone();
        let worker_exited = Arc::new(AtomicBool::new(false));
        let worker_exited_flag = Arc::clone(&worker_exited);
        let mut slow_recorder = LiveAudioRecorder {
            control: a_ctrl,
            parent_control: p_ctrl.clone(),
            finishing: Arc::clone(&finishing),
            handle: Some(std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    // 观察到正常结束信号后才触发父任务中止，不依赖两个线程的启动顺序。
                    if worker_finishing.load(Ordering::SeqCst)
                        && read_control(&worker_a_ctrl) == "cancel"
                        && read_control(&trigger_ctrl) == "run"
                    {
                        fs::write(&trigger_ctrl, parent_word).unwrap();
                    }
                    if !worker_finishing.load(Ordering::SeqCst)
                        && read_control(&worker_a_ctrl) == parent_word
                    {
                        // Also take >200ms after observing abort to verify `finish()` joins instead of detaching!
                        std::thread::sleep(Duration::from_millis(240));
                        worker_exited_flag.store(true, Ordering::SeqCst);
                        return Err(expected_err.into());
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err("timed out waiting for propagated parent abort".into())
            })),
        };
        let err = slow_recorder.finish().unwrap_err();
        assert_eq!(err, expected_err);
        assert!(!finishing.load(Ordering::SeqCst));
        assert!(
            worker_exited.load(Ordering::SeqCst),
            "finish() must join audio worker before returning on parent {parent_word}"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ll_hls_ad_policy_and_timeline_insert_preserve_discontinuity_across_parts() {
    // 1. apply_ad_policy preserves pending_gap for parent full segment when EXT-X-PART entries precede it.
    let text = concat!(
        "#EXTM3U\n",
        "#EXT-X-MEDIA-SEQUENCE:10\n",
        "#EXT-X-PART-INF:PART-TARGET=0.5\n",
        "#EXTINF:1.0,\n",
        "main10.m4s\n",
        "#EXT-X-CUE-OUT:2\n",
        "#EXTINF:1.0,\n",
        "ad11.m4s\n",
        "#EXT-X-CUE-IN\n",
        "#EXT-X-PART:DURATION=0.5,URI=\"main12.0.m4s\"\n",
        "#EXT-X-PART:DURATION=0.5,URI=\"main12.1.m4s\"\n",
        "#EXTINF:1.0,\n",
        "main12.m4s\n",
        "#EXTINF:1.0,\n",
        "main13.m4s\n",
    );
    let mut playlist = parse_playlist(text, "https://cdn.test/live.m3u8").unwrap();
    apply_ad_policy(&mut playlist, true);
    assert_eq!(playlist.segments.len(), 5);
    assert!(playlist.segments[1].is_part && playlist.segments[1].discontinuity);
    assert!(playlist.segments[2].is_part && !playlist.segments[2].discontinuity);
    assert!(
        !playlist.segments[3].is_part && playlist.segments[3].discontinuity,
        "parent full segment after ad-filtered parts must retain discontinuity"
    );
    assert!(!playlist.segments[4].discontinuity);

    let pending = pending_segments(&playlist, &[]);
    assert_eq!(pending.len(), 3);
    assert!(
        pending[1].discontinuity,
        "selected full segment main12.m4s must carry discontinuity"
    );

    // 2. LiveTimeline::insert preserves existing.discontinuity when full segment replaces parts.
    let root = std::env::temp_dir().join(format!(
        "hls-g3-3-discont-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("segments")).unwrap();
    let part0 = root.join("segments/000000.ts");
    let part1 = root.join("segments/000001.ts");
    let full = root.join("segments/000002.ts");
    fs::write(&part0, b"P0").unwrap();
    fs::write(&part1, b"P1").unwrap();
    fs::write(&full, b"FULL").unwrap();
    let mut timeline = LiveTimeline::default();
    timeline.insert(TimelineEntry {
        identity: "id-p0".into(),
        uri: "https://cdn.test/12.0.ts".into(),
        media_sequence: 12,
        part_index: Some(0),
        path: part0.clone(),
        duration: 0.5,
        discontinuity: true,
        init_map_path: None,
    });
    timeline.insert(TimelineEntry {
        identity: "id-p1".into(),
        uri: "https://cdn.test/12.1.ts".into(),
        media_sequence: 12,
        part_index: Some(1),
        path: part1.clone(),
        duration: 0.5,
        discontinuity: false,
        init_map_path: None,
    });
    timeline.insert(TimelineEntry {
        identity: "id-full".into(),
        uri: "https://cdn.test/12.ts".into(),
        media_sequence: 12,
        part_index: None,
        path: full,
        duration: 1.0,
        discontinuity: false,
        init_map_path: None,
    });
    assert_eq!(timeline.entries.len(), 1);
    assert!(
        timeline.entries[0].discontinuity,
        "full segment replacing discontinuous part must inherit discontinuity"
    );
    assert!(!part0.exists() && !part1.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_hls_sequence_reset_appends_monotonically_without_overwriting_and_persists_epoch() {
    let root = std::env::temp_dir().join(format!(
        "hls-g3-4-seq-reset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("segments")).unwrap();
    let p_before = parse_playlist(
        "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2.0,\nepoch1/s100.ts\n#EXTINF:2.0,\nepoch1/s101.ts\n",
        "https://cdn.test/live.m3u8",
    )
    .unwrap();
    let mut timeline = LiveTimeline::default();
    timeline.observe_playlist(&p_before);
    assert_eq!(timeline.sequence_offset, 0);
    for (slot, seg) in p_before.segments.iter().enumerate() {
        let path = root.join(format!("segments/{slot:06}.ts"));
        fs::write(&path, format!("E1-{slot}")).unwrap();
        timeline.insert(TimelineEntry {
            identity: live_segment_identity(seg, timeline.sequence_offset),
            uri: stable_media_url(&seg.uri),
            media_sequence: timeline.effective_sequence(seg.media_sequence),
            part_index: seg.part_index,
            path,
            duration: seg.duration,
            discontinuity: seg.discontinuity,
            init_map_path: None,
        });
    }
    timeline.next_slot = 2;

    // Encoder reconnects and resets #EXT-X-MEDIA-SEQUENCE back to 0 with new segment URIs.
    let p_reset = parse_playlist(
        "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\nepoch2/s0.ts\n#EXTINF:2.0,\nepoch2/s1.ts\n",
        "https://cdn.test/live.m3u8",
    )
    .unwrap();
    timeline.observe_playlist(&p_reset);
    assert_eq!(timeline.sequence_offset, 102);
    assert!(timeline.pending_epoch_discontinuity);

    let pending = pending_live_segments(&p_reset, &timeline);
    assert_eq!(pending.len(), 2);
    for (idx, seg) in pending.iter().enumerate() {
        let slot = timeline.next_slot;
        timeline.next_slot += 1;
        let path = root.join(format!("segments/{slot:06}.ts"));
        fs::write(&path, format!("E2-{idx}")).unwrap();
        let discont =
            seg.discontinuity || std::mem::take(&mut timeline.pending_epoch_discontinuity);
        timeline.insert(TimelineEntry {
            identity: live_segment_identity(seg, timeline.sequence_offset),
            uri: stable_media_url(&seg.uri),
            media_sequence: timeline.effective_sequence(seg.media_sequence),
            part_index: seg.part_index,
            path,
            duration: seg.duration,
            discontinuity: discont,
            init_map_path: None,
        });
    }

    // Persist and reload live_state.json to verify resume keeps epoch offset and order.
    let state_path = root.join("live_state.json");
    timeline.save(&state_path).unwrap();
    let reloaded = LiveTimeline::load(&root);
    assert_eq!(reloaded.sequence_offset, 102);
    assert_eq!(reloaded.entries.len(), 4);
    let seqs: Vec<u64> = reloaded.entries.iter().map(|e| e.media_sequence).collect();
    assert_eq!(seqs, vec![100, 101, 102, 103]);
    assert!(reloaded.entries[2].discontinuity);
    assert!(!reloaded.entries[3].discontinuity);
    let payloads: Vec<String> = reloaded
        .entries
        .iter()
        .map(|e| fs::read_to_string(&e.path).unwrap())
        .collect();
    assert_eq!(payloads, vec!["E1-0", "E1-1", "E2-0", "E2-1"]);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_audio_recorder_finish_waits_beyond_200ms_for_canceled_worker_join() {
    let root = std::env::temp_dir().join(format!(
        "hls-live-audio-join-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let audio_dir = root.join("audio");
    fs::create_dir_all(&audio_dir).unwrap();
    let parent_control = root.join("parent.control");
    let audio_control = root.join("audio.control");
    fs::write(&parent_control, "cancel").unwrap();
    fs::write(&audio_control, "run").unwrap();

    let exited = Arc::new(AtomicBool::new(false));
    let worker_exited = Arc::clone(&exited);
    let worker_control = audio_control.clone();
    let worker_done_file = audio_dir.join("teardown.done");
    let handle = std::thread::spawn(move || -> Result<PathBuf, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while read_control(&worker_control) != "cancel" {
            assert!(
                std::time::Instant::now() < deadline,
                "audio worker did not observe propagated cancel"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Simulate FFmpeg / WinHTTP teardown taking > 200ms (previously detached early).
        std::thread::sleep(std::time::Duration::from_millis(320));
        fs::write(&worker_done_file, b"flushed").unwrap();
        worker_exited.store(true, Ordering::SeqCst);
        Err("canceled".into())
    });

    let mut recorder = LiveAudioRecorder {
        control: audio_control,
        parent_control,
        finishing: Arc::new(AtomicBool::new(false)),
        handle: Some(handle),
    };
    let started = std::time::Instant::now();
    let err = recorder.finish().unwrap_err();
    assert_eq!(err, "canceled");
    assert!(
        exited.load(Ordering::SeqCst),
        "LiveAudioRecorder::finish must block until the audio worker fully exits"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(300),
        "finish returned before delayed audio teardown completed: {:?}",
        started.elapsed()
    );
    assert!(audio_dir.join("teardown.done").is_file());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn stable_media_url_strips_cloud_cdn_signatures_while_preserving_live_segment_params() {
    // 1. Alibaba Cloud OSS V1 & V4 (including `x-oss-security-token` and `x-oss- credential`).
    let oss_v1 = "https://media-bucket.oss-cn-shanghai.aliyuncs.com/vod/seg-001.ts?OSSAccessKeyId=LTAI111&Expires=1730000100&Signature=sigA&x-oss-security-token=stsA";
    let oss_v4 = "https://MEDIA-BUCKET.oss-cn-shanghai.aliyuncs.com:443/vod/seg-001.ts?x-oss-signature-version=OSS4-HMAC-SHA256&x-oss-credential=credB&x-oss-%20credential=credB&x-oss-date=20261126T000000Z&x-oss-expires=3600&x-oss-signature=sigB";
    let oss_spaced = "https://media-bucket.oss-cn-shanghai.aliyuncs.com/vod/seg-001.ts?x-oss- credential=credC&x-oss-date=20261126T010000Z&x-oss-expires=900&x-oss-signature=sigC";
    assert_eq!(
        stable_media_url(oss_v1),
        "https://media-bucket.oss-cn-shanghai.aliyuncs.com/vod/seg-001.ts"
    );
    assert_eq!(stable_media_url(oss_v1), stable_media_url(oss_v4));
    assert_eq!(stable_media_url(oss_v1), stable_media_url(oss_spaced));

    // 2. Tencent COS signed URLs.
    let cos_1 = "https://vod-1250000000.cos.ap-guangzhou.myqcloud.com/hls/0001.ts?q-sign-algorithm=sha1&q-ak=AKID111&q-sign-time=1730000000;1730003600&q-key-time=1730000000;1730003600&q-header-list=host&q-url-param-list=&q-signature=aaaa1111&x-cos-security-token=tok1";
    let cos_2 = "https://vod-1250000000.cos.ap-guangzhou.myqcloud.com/hls/0001.ts?q-signature=bbbb2222&q-url-param-list=&q-header-list=host&q-key-time=1730010000;1730013600&q-sign-time=1730010000;1730013600&q-ak=AKID222&q-sign-algorithm=sha1&x-cos-security-token=tok2";
    assert_eq!(
        stable_media_url(cos_1),
        "https://vod-1250000000.cos.ap-guangzhou.myqcloud.com/hls/0001.ts"
    );
    assert_eq!(stable_media_url(cos_1), stable_media_url(cos_2));

    // 3. AWS S3 V4 & V2 signed URLs.
    let s3_1 = "https://bucket.s3.amazonaws.com/stream/seg0.m4s?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA1&X-Amz-Date=20261126T000000Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host&X-Amz-Signature=111";
    let s3_2 = "https://bucket.s3.amazonaws.com/stream/seg0.m4s?AWSAccessKeyId=AKIA2&Expires=1790000000&Signature=222&security-token=sts2";
    assert_eq!(
        stable_media_url(s3_1),
        "https://bucket.s3.amazonaws.com/stream/seg0.m4s"
    );
    assert_eq!(stable_media_url(s3_1), stable_media_url(s3_2));

    // 4. Bilibili CDN & MCDN signed segment URLs.
    let bili_1 = "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/567890-1-30080.m4s?e=ig8euxZM&uipk=5&nbs=1&deadline=1730000000&gen=playurlv2&os=cosbv&oi=11111&trid=aaaa1111&mid=12345&platform=pc&og=cos&upsig=deadbeef1111&uparams=e,uipk,nbs,deadline,gen,os,oi,trid,mid,platform,og&orderid=0,3&logo=80000000";
    let bili_2 = "https://upos-sz-mirrorcos.bilivideo.com:443/upgcxcode/12/34/567890-1-30080.m4s?e=rotated99&uipk=5&nbs=1&deadline=1730099999&gen=playurlv2&os=bcache&oi=22222&trid=bbbb2222&mid=99999&platform=html5&og=hw&upsig=cafebabe2222&uparams=e,deadline,trid&orderid=1,3&logo=00000000";
    assert_eq!(
        stable_media_url(bili_1),
        "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/567890-1-30080.m4s"
    );
    assert_eq!(stable_media_url(bili_1), stable_media_url(bili_2));

    // 5. Tencent CDN / Wangsu / Aliyun CDN / Akamai / CloudFront tokens.
    let tx_ws_1 = "https://live.cdn.test/vod/chunk.ts?txSecret=aaa&txTime=65000001&wsSecret=bbb&wsTime=65000001&auth_key=1730000000-0-0-abc&hdnts=exp=1~hmac=111&hdnea=st=1~exp=2~hmac=222&Policy=p1&Key-Pair-Id=K1&sign=s1";
    let tx_ws_2 = "https://live.cdn.test/vod/chunk.ts?txSecret=zzz&txTime=65009999&wsSecret=yyy&wsTime=65009999&auth_key=1730099999-0-0-def&hdnts=exp=9~hmac=999&hdnea=st=5~exp=9~hmac=888&Policy=p2&Key-Pair-Id=K2&sign=s2";
    assert_eq!(
        stable_media_url(tx_ws_1),
        "https://live.cdn.test/vod/chunk.ts"
    );
    assert_eq!(stable_media_url(tx_ws_1), stable_media_url(tx_ws_2));

    // 6. CRITICAL INVARIANT (G4-1): segment-identifying query params (`t`, `ts`, `timestamp`,
    // `time`, standalone `e`, `seq`, `msn`, `part`, `num`, `number`, `segment`, `seg`) NEVER collide!
    for param in [
        "t",
        "ts",
        "timestamp",
        "time",
        "e",
        "seq",
        "msn",
        "part",
        "num",
        "number",
        "segment",
        "seg",
    ] {
        let seg_a = stable_media_url(&format!(
            "https://cdn.example.test/live/chunk.m4s?{param}=1001&x-oss-expires=900&x-oss-signature=sig1&q-signature=q1&txSecret=tx1&txTime=111"
        ));
        let seg_b = stable_media_url(&format!(
            "https://cdn.example.test/live/chunk.m4s?{param}=1002&x-oss-expires=900&x-oss-signature=sig1&q-signature=q1&txSecret=tx1&txTime=111"
        ));
        let seg_a_rotated = stable_media_url(&format!(
            "https://cdn.example.test/live/chunk.m4s?{param}=1001&x-oss-expires=3600&x-oss-signature=sig9&q-signature=q9&txSecret=tx9&txTime=999"
        ));
        assert_ne!(seg_a, seg_b, "segment query ?{param}= must stay distinct");
        assert_eq!(
            seg_a, seg_a_rotated,
            "rotated CDN signature with same ?{param}= must match"
        );
    }
}

#[test]
fn live_hls_reload_retries_transient_resets_and_aborts_fast_on_fatal_errors_or_control() {
    use std::io::Write;
    use std::net::TcpListener;

    let root = std::env::temp_dir().join(format!(
        "hls-reload-retry-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let previous = parse_playlist(
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\ns1.ts\n",
        "http://127.0.0.1/live.m3u8",
    )
    .unwrap();

    // 1. Blocking URL reset immediately falls back to base `url`; two resets on base `url`
    // then succeed on 2nd retry with 250ms + 500ms backoff (~750ms).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&hits);
    let server = std::thread::spawn(move || {
        for idx in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = std::io::Read::read(&mut stream, &mut req);
            srv_hits.fetch_add(1, Ordering::SeqCst);
            if idx < 3 {
                drop(stream);
            } else {
                let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:2.0,\ns2.ts\n#EXT-X-ENDLIST\n";
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        }
    });
    let started = Instant::now();
    let reloaded = reload_playlist(
        &format!("http://{addr}/live.m3u8"),
        &HashMap::new(),
        "",
        &previous,
        &control,
        RetryPolicy::exponential(std::time::Duration::from_millis(250), 2),
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    assert!(reloaded.end_list);
    assert!(
        started.elapsed() >= Duration::from_millis(650),
        "expected ~750ms backoff across 2 retries on base url, got {:?}",
        started.elapsed()
    );

    // 1b. W3-A1: Signed CDN / WAF rejecting `_HLS_msn` with 403/401/404/405 immediately falls
    // back to the original signed `url` without sleeping and succeeds!
    for waf_status in [401u16, 403, 404, 405] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let waf_hits = Arc::new(AtomicUsize::new(0));
        let srv_hits = Arc::clone(&waf_hits);
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 512];
                let n = std::io::Read::read(&mut stream, &mut req).unwrap_or(0);
                let req_line = String::from_utf8_lossy(&req[..n]);
                srv_hits.fetch_add(1, Ordering::SeqCst);
                if req_line.contains("_HLS_msn=") {
                    let resp = format!(
                        "HTTP/1.1 {waf_status} SignatureMismatch\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:2.0,\ns2.ts\n#EXT-X-ENDLIST\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(header.as_bytes()).unwrap();
                    stream.write_all(body).unwrap();
                }
            }
        });
        let t_waf = Instant::now();
        let ok_playlist = reload_playlist(
            &format!("http://{addr}/live.m3u8?Signature=valid"),
            &HashMap::new(),
            "",
            &previous,
            &control,
            RetryPolicy::exponential(std::time::Duration::from_millis(250), 2),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(waf_hits.load(Ordering::SeqCst), 2);
        assert!(ok_playlist.end_list);
        assert!(
            t_waf.elapsed() < Duration::from_millis(220),
            "signed URL fallback on {waf_status} must not sleep: {:?}",
            t_waf.elapsed()
        );
    }

    // 2. Non-retryable HTTP 401/403/404 on BOTH blocking_url and base `url` abort immediately without retry sleep.
    for status in [401u16, 403, 404] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_hits = Arc::new(AtomicUsize::new(0));
        let srv_hits = Arc::clone(&status_hits);
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 512];
                let _ = std::io::Read::read(&mut stream, &mut req);
                srv_hits.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 {status} Denied\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let t0 = Instant::now();
        let err = reload_playlist(
            &format!("http://{addr}/live.m3u8"),
            &HashMap::new(),
            "",
            &previous,
            &control,
            RetryPolicy::exponential(std::time::Duration::from_millis(250), 2),
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(
            status_hits.load(Ordering::SeqCst),
            2,
            "HTTP {status} tries blocking_url then immediate base url fallback with zero retries"
        );
        assert!(err.contains(&format!("HTTP {status}")), "{err}");
        assert!(
            t0.elapsed() < Duration::from_millis(220),
            "HTTP {status} slept: {:?}",
            t0.elapsed()
        );
    }

    for fatal in [
        "下载地址不在允许的域名范围内",
        "public URL cannot target a private network",
        "proxy not configured",
        "invalid WinHTTP proxy",
        "unsupported proxy scheme",
        "手动代理模式未配置代理服务器地址",
        "HLS playlist HTTP 403",
    ] {
        assert!(!is_retryable_live_manifest_error(fatal), "{fatal}");
    }
    // W3-A2: Transient proxy transport errors MUST remain retryable!
    for transient_proxy in [
        "connection reset by peer",
        "HLS playlist HTTP 503",
        "Proxy CONNECT aborted",
        "Received HTTP code 502 from proxy after CONNECT",
        "Received HTTP code 503 from proxy after CONNECT",
        "代理连接或握手超时",
    ] {
        assert!(
            is_retryable_live_manifest_error(transient_proxy),
            "transient proxy/network error must retry: {transient_proxy}"
        );
    }

    // 3. Control word ("finish" / "pause" / "cancel") wakes retry sleep immediately.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let wake_ctrl = control.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
        std::thread::sleep(Duration::from_millis(40));
        fs::write(&wake_ctrl, "finish").unwrap();
    });
    let t_wake = Instant::now();
    let err = reload_playlist(
        &format!("http://{addr}/live.m3u8"),
        &HashMap::new(),
        "",
        &previous,
        &control,
        RetryPolicy::exponential(std::time::Duration::from_millis(250), 2),
    )
    .unwrap_err();
    server.join().unwrap();
    assert_eq!(err, "finish");
    assert!(
        t_wake.elapsed() < Duration::from_millis(220),
        "finish must abort retry sleep promptly: {:?}",
        t_wake.elapsed()
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn variant_without_declared_audio_or_subtitles_group_preserves_embedded_audio_and_skips_other_groups(
) {
    // Master playlist mixing:
    // - Variant A1 (1080p) declaring AUDIO="aud-a", SUBTITLES="sub-a"
    // - Variant A2 (480p) declaring AUDIO="aud-b", SUBTITLES="sub-b"
    // - Variant B  (720p) with embedded audio and NO AUDIO/SUBTITLES attributes
    let master = concat!(
        "#EXTM3U\n",
        "#EXT-X-VERSION:4\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud-a\",NAME=\"Director\",LANGUAGE=\"en\",DEFAULT=NO,AUTOSELECT=NO,URI=\"aud-a-dir.m3u8\"\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud-a\",NAME=\"Main A\",LANGUAGE=\"en\",DEFAULT=NO,AUTOSELECT=YES,URI=\"aud-a-main.m3u8\"\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud-b\",NAME=\"Main B\",LANGUAGE=\"ja\",DEFAULT=YES,AUTOSELECT=YES,URI=\"aud-b-main.m3u8\"\n",
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub-a\",NAME=\"English A\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"sub-a-en.m3u8\"\n",
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub-b\",NAME=\"Japanese B\",LANGUAGE=\"ja\",DEFAULT=YES,URI=\"sub-b-ja.m3u8\"\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"aud-a\",SUBTITLES=\"sub-a\"\n",
        "video-a1.m3u8\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720\n",
        "video-b-embedded.m3u8\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=854x480,AUDIO=\"aud-b\",SUBTITLES=\"sub-b\"\n",
        "video-a2.m3u8\n",
    );
    let parsed = parse_playlist(master, "https://cdn.test/master.m3u8").unwrap();

    // Variant B (720p) declares neither AUDIO nor SUBTITLES -> MUST return None / empty!
    let variant_b = select_variant_for(&parsed, 0, 720, "").unwrap();
    assert_eq!(variant_b.uri, "https://cdn.test/video-b-embedded.m3u8");
    assert!(variant_b.audio_group.is_empty());
    assert!(variant_b.subtitles_group.is_empty());
    assert!(
        select_audio_track(&parsed, variant_b, "").is_none(),
        "variant without AUDIO attribute must keep embedded audio"
    );
    assert!(
        select_audio_track(&parsed, variant_b, "Main B").is_none(),
        "preferred audio must not pull an external track from another group when AUDIO is omitted"
    );
    assert!(
        select_subtitles(&parsed, variant_b).is_empty(),
        "variant without SUBTITLES attribute must not pull subtitle tracks from other groups"
    );

    // Variant A1 (1080p) declares AUDIO="aud-a", SUBTITLES="sub-a" -> strictly scoped to aud-a / sub-a,
    // and AUTOSELECT=YES wins over AUTOSELECT=NO within aud-a.
    let variant_a1 = select_variant_for(&parsed, 0, 1080, "").unwrap();
    assert_eq!(variant_a1.audio_group, "aud-a");
    assert_eq!(variant_a1.subtitles_group, "sub-a");
    let audio_a1 = select_audio_track(&parsed, variant_a1, "").unwrap();
    assert_eq!(audio_a1.name, "Main A");
    assert_eq!(
        audio_a1.uri.as_deref(),
        Some("https://cdn.test/aud-a-main.m3u8")
    );
    let subs_a1 = select_subtitles(&parsed, variant_a1);
    assert_eq!(subs_a1.len(), 1);
    assert_eq!(subs_a1[0].group_id, "sub-a");
    assert_eq!(
        subs_a1[0].uri.as_deref(),
        Some("https://cdn.test/sub-a-en.m3u8")
    );

    // Variant A2 (480p) declares AUDIO="aud-b", SUBTITLES="sub-b" -> strictly scoped to aud-b / sub-b.
    let variant_a2 = select_variant_for(&parsed, 0, 480, "").unwrap();
    let audio_a2 = select_audio_track(&parsed, variant_a2, "").unwrap();
    assert_eq!(audio_a2.group_id, "aud-b");
    let subs_a2 = select_subtitles(&parsed, variant_a2);
    assert_eq!(subs_a2.len(), 1);
    assert_eq!(subs_a2[0].group_id, "sub-b");

    // End-to-end VOD and Live selection against local HTTP server: selecting Variant B must
    // succeed even when other groups' external audio/subtitle URLs return 404 (and must never
    // request them).
    use std::io::{Read, Write};
    use std::net::TcpListener;
    for is_live in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hit_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let srv_hits = Arc::clone(&hit_paths);
        let master_body = master.as_bytes().to_vec();
        let variant_body = if is_live {
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\nb0.ts\n"
                .to_vec()
        } else {
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.0,\nb0.ts\n#EXT-X-ENDLIST\n"
                .to_vec()
        };
        let root = std::env::temp_dir().join(format!(
            "hls-cr-p1-1-{}-{}",
            if is_live { "live" } else { "vod" },
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let stop_ctl = control.clone();
        let expected_requests = 3usize; // master, video-b-embedded.m3u8, b0.ts
        let server = std::thread::spawn(move || {
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                srv_hits.lock().unwrap().push(path.clone());
                let (status, body): (&str, Vec<u8>) = match path.as_str() {
                    "/master.m3u8" => ("200 OK", master_body.clone()),
                    "/video-b-embedded.m3u8" => ("200 OK", variant_body.clone()),
                    "/b0.ts" => {
                        if is_live {
                            let _ = fs::write(&stop_ctl, "finish");
                        }
                        ("200 OK", b"EMBEDDED-AV-TS".to_vec())
                    }
                    _ => (
                        "404 Not Found",
                        b"unexpected external group request".to_vec(),
                    ),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        let output = download_hls_with(
            &format!("http://{addr}/master.m3u8"),
            &HashMap::new(),
            "",
            &root,
            &control,
            HlsDownloadOptions {
                live: is_live,
                preferred_height: 720,
                download_subtitles: true,
                remux_ts_to_mp4: false,
                ..HlsDownloadOptions::default()
            },
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"EMBEDDED-AV-TS");
        let paths = hit_paths.lock().unwrap().clone();
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("aud-") || p.contains("sub-")),
            "mode live={is_live} must not fetch external audio/subtitle groups: {paths:?}"
        );
        assert!(
            !root.join("subs").exists(),
            "mode live={is_live} must not publish unrelated subtitle sidecars"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn hls_vod_and_live_subtitles_apply_ext_x_map_headers_switches_and_33bit_wraparound() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let before_wrap = (1u64 << 33) - 90_000; // 2^33 - 1s
    let map_wrap_a = format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{before_wrap}\n\n");
    let map_wrap_b = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n".to_string();
    let map_reset_c = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n".to_string();
    let combined_maps = format!("{map_wrap_a}{map_wrap_b}");
    let map_a_len = map_wrap_a.len();
    let map_b_len = map_wrap_b.len();

    let seg0_body = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nBefore wrap via MAP A\n";
    let seg1_body = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nAfter wrap via MAP B\n";
    let seg2_body = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nReset via DISCONTINUITY + MAP C\n";

    let vod_playlist = format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:7\n\
         #EXT-X-TARGETDURATION:4\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-MAP:URI=\"maps.vtt\",BYTERANGE=\"{map_a_len}@0\"\n\
         #EXTINF:4.0,\n\
         seg0.vtt\n\
         #EXT-X-MAP:URI=\"maps.vtt\",BYTERANGE=\"{map_b_len}@{map_a_len}\"\n\
         #EXTINF:4.0,\n\
         seg1.vtt\n\
         #EXT-X-DISCONTINUITY\n\
         #EXT-X-MAP:URI=\"map-c.vtt\"\n\
         #EXTINF:4.0,\n\
         seg2.vtt\n\
         #EXT-X-ENDLIST\n"
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let map_hits = Arc::new(Mutex::new(0usize));
    let srv_map_hits = Arc::clone(&map_hits);
    let combined_bytes = combined_maps.as_bytes().to_vec();
    let map_c_bytes = map_reset_c.as_bytes().to_vec();
    let vod_bytes = vod_playlist.as_bytes().to_vec();
    let live_poll1 = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-MAP:URI=\"maps.vtt\",BYTERANGE=\"{map_a_len}@0\"\n\
         #EXTINF:4.0,\nseg0.vtt\n\
         #EXT-X-MAP:URI=\"maps.vtt\",BYTERANGE=\"{map_b_len}@{map_a_len}\"\n\
         #EXTINF:4.0,\nseg1.vtt\n"
    )
    .into_bytes();
    let live_poll2 = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
         #EXT-X-MAP:URI=\"maps.vtt\",BYTERANGE=\"{map_b_len}@{map_a_len}\"\n\
         #EXTINF:4.0,\nseg1.vtt\n\
         #EXT-X-DISCONTINUITY\n\
         #EXT-X-MAP:URI=\"map-c.vtt\"\n\
         #EXTINF:4.0,\nseg2.vtt\n"
    )
    .into_bytes();
    let live_poll_count = Arc::new(Mutex::new(0usize));
    let srv_live_polls = Arc::clone(&live_poll_count);

    // Serve VOD (7 requests: playlist, mapA, seg0, mapB, seg1, mapC, seg2)
    // + Live poll 1 (5 requests: live.m3u8, mapA, seg0, mapB, seg1)
    // + Live poll 2 (3 requests: live.m3u8, mapC, seg2).
    let server = std::thread::spawn(move || {
        for _ in 0..15 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("")
                .to_string();
            let range = req.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("range")
                    .then(|| v.trim().strip_prefix("bytes="))
                    .flatten()
            });
            match path.as_str() {
                "/vod.m3u8" => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        vod_bytes.len()
                    );
                    let _ = stream.write_all(&vod_bytes);
                }
                "/live.m3u8" => {
                    let mut count = srv_live_polls.lock().unwrap();
                    *count += 1;
                    let body = if *count == 1 {
                        &live_poll1
                    } else {
                        &live_poll2
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(body);
                }
                "/maps.vtt" => {
                    *srv_map_hits.lock().unwrap() += 1;
                    if let Some((start, end)) = range.and_then(|r| {
                        let (a, b) = r.split_once('-')?;
                        Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                    }) {
                        let slice = &combined_bytes[start..=end.min(combined_bytes.len() - 1)];
                        let _ = write!(
                            stream,
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            start + slice.len() - 1,
                            combined_bytes.len(),
                            slice.len()
                        );
                        let _ = stream.write_all(slice);
                    } else {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            combined_bytes.len()
                        );
                        let _ = stream.write_all(&combined_bytes);
                    }
                }
                "/map-c.vtt" => {
                    *srv_map_hits.lock().unwrap() += 1;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        map_c_bytes.len()
                    );
                    let _ = stream.write_all(&map_c_bytes);
                }
                "/seg0.vtt" | "/seg1.vtt" | "/seg2.vtt" => {
                    let body = match path.as_str() {
                        "/seg0.vtt" => seg0_body.as_bytes(),
                        "/seg1.vtt" => seg1_body.as_bytes(),
                        _ => seg2_body.as_bytes(),
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(body);
                }
                _ => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
            }
        }
    });

    let root = std::env::temp_dir().join(format!("hls-sub-map-wrap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    // 1. VOD subtitle download with EXT-X-MAP (byterange + switch) + 33-bit wrap + DISCONTINUITY.
    let vod_out = root.join("vod.vtt");
    download_vod_subtitle(
        &format!("http://{addr}/vod.m3u8"),
        &HashMap::new(),
        "",
        &vod_out,
        &control,
        Some(0),
    )
    .unwrap();
    let vod_merged = fs::read_to_string(&vod_out).unwrap();
    assert!(
        vod_merged.contains("26:30:42.718 --> 26:30:43.718\nBefore wrap via MAP A"),
        "VOD MAP A offset missing:\n{vod_merged}"
    );
    assert!(
        vod_merged.contains("26:30:44.718 --> 26:30:45.718\nAfter wrap via MAP B"),
        "VOD MAP B must unwrap 33-bit rollover:\n{vod_merged}"
    );
    assert!(
        vod_merged.contains("00:00:01.000 --> 00:00:02.000\nReset via DISCONTINUITY + MAP C"),
        "VOD DISCONTINUITY + MAP C must reset clock epoch:\n{vod_merged}"
    );

    // 2. Live subtitle capture across two polls + reload from live_subtitles.json before publish.
    let live_root = root.join("live");
    fs::create_dir_all(&live_root).unwrap();
    let track = Rendition {
        kind: "SUBTITLES".into(),
        group_id: "subs".into(),
        name: "English".into(),
        language: "en".into(),
        uri: Some(format!("http://{addr}/live.m3u8")),
        default: true,
        autoselect: true,
    };
    let mut live_session = LiveSubSession::load(&live_root, std::slice::from_ref(&track));
    live_session.capture(&HashMap::new(), "", &live_root, &control);
    live_session.capture(&HashMap::new(), "", &live_root, &control);
    server.join().unwrap();

    // Reload persisted live_subtitles.json to verify init_map_file and discontinuity survive restart.
    let reloaded = LiveSubSession::load(&live_root, std::slice::from_ref(&track));
    let published = reloaded.publish(&live_root, Some(0));
    assert_eq!(published.len(), 1);
    let live_merged = fs::read_to_string(&published[0]).unwrap();
    assert!(
        live_merged.contains("26:30:42.718 --> 26:30:43.718\nBefore wrap via MAP A"),
        "Live MAP A offset missing:\n{live_merged}"
    );
    assert!(
        live_merged.contains("26:30:44.718 --> 26:30:45.718\nAfter wrap via MAP B"),
        "Live MAP B must unwrap 33-bit rollover:\n{live_merged}"
    );
    assert!(
        live_merged.contains("00:00:01.000 --> 00:00:02.000\nReset via DISCONTINUITY + MAP C"),
        "Live DISCONTINUITY + MAP C must reset clock epoch:\n{live_merged}"
    );
    assert_eq!(
        *map_hits.lock().unwrap(),
        6,
        "VOD fetched 3 distinct maps + Live fetched 3 distinct maps (no duplicate fetch of MAP B on poll 2)"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_subtitle_clock_survives_a_sliding_window_and_session_reload() {
    let before_wrap = (1u64 << 33) - 90_000;
    let before = format!(
        "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{before_wrap}\n\n00:00:00.000 --> 00:00:01.000\nbefore\n"
    );
    for (reload, gap, next_sequence, reset) in [
        (false, true, 1, true),
        (true, true, 1, true),
        (true, true, 0, true),
        (true, false, 1, true),
        (true, false, 0, false),
    ] {
        let first = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:20\n#EXTINF:4,\nbefore.vtt\n{}",
            if gap {
                "#EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXTINF:4,\ngap.vtt\n"
            } else {
                ""
            }
        );
        let second = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:22\n#EXT-X-DISCONTINUITY-SEQUENCE:{next_sequence}\n#EXTINF:4,\nafter.vtt\n#EXTINF:4,\nlater.vtt\n"
        );
        let before = before.clone();
        let origin = super::super::harness::serve_dynamic(Arc::new(move |path, hit| {
            let response = match path {
                "/live.m3u8" if hit == 1 => &first,
                "/live.m3u8" => &second,
                "/before.vtt" => &before,
                "/after.vtt" => "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n00:00:00.000 --> 00:00:01.000\nafter\n",
                "/later.vtt" => "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:450000\n\n00:00:00.000 --> 00:00:01.000\nlater\n",
                _ => return None,
            };
            Some(response.as_bytes().to_vec())
        }));
        let root = std::env::temp_dir().join(format!(
            "hls-live-sub-clock-{}-{}",
            std::process::id(),
            origin.base.rsplit(':').next().unwrap()
        ));
        fs::create_dir_all(&root).unwrap();
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let track = [Rendition {
            kind: "SUBTITLES".into(),
            group_id: "subs".into(),
            name: "English".into(),
            language: "en".into(),
            uri: Some(format!("{}/live.m3u8", origin.base)),
            default: true,
            autoselect: true,
        }];
        let mut session = LiveSubSession::load(&root, &track);
        session.capture(&HashMap::new(), "", &root, &control);
        assert_eq!(session.tracks[0].count, 1);
        if reload {
            session = LiveSubSession::load(&root, &track);
        }
        session.capture(&HashMap::new(), "", &root, &control);
        assert_eq!(session.tracks[0].count, 3);
        assert_eq!(session.tracks[0].segments[1].discontinuity, reset);
        assert!(!session.tracks[0].segments[2].discontinuity);
        let published = LiveSubSession::load(&root, &track).publish(&root, Some(0));
        let merged = fs::read_to_string(&published[0]).unwrap();
        assert!(
            merged.contains("26:30:42.718 --> 26:30:43.718\nbefore"),
            "{merged}"
        );
        let (after, later) = if reset {
            (
                "00:00:01.000 --> 00:00:02.000",
                "00:00:05.000 --> 00:00:06.000",
            )
        } else {
            (
                "26:30:44.718 --> 26:30:45.718",
                "26:30:48.718 --> 26:30:49.718",
            )
        };
        assert!(merged.contains(&format!("{after}\nafter")), "{merged}");
        assert!(merged.contains(&format!("{later}\nlater")), "{merged}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn live_subtitle_old_gaps_do_not_rearm_consumed_discontinuities() {
    let origin = super::super::harness::serve_dynamic(Arc::new(|path, hit| {
        let response = match path {
            "/live.m3u8" if hit == 1 => concat!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:20\n",
                "#EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXTINF:4,\ngap.vtt\n",
                "#EXT-X-DISCONTINUITY\n#EXTINF:4,\nbefore.vtt\n",
            ),
            "/live.m3u8" => concat!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:20\n",
                "#EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXTINF:4,\ngap.vtt\n",
                "#EXT-X-DISCONTINUITY\n#EXTINF:4,\nbefore.vtt\n",
                "#EXTINF:4,\nafter.vtt\n",
            ),
            "/before.vtt" => "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:8589844592\n\n00:00:00.000 --> 00:00:01.000\nbefore\n",
            "/after.vtt" => "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n00:00:00.000 --> 00:00:01.000\nafter\n",
            _ => return None,
        };
        Some(response.as_bytes().to_vec())
    }));
    let root = std::env::temp_dir().join(format!(
        "hls-live-sub-old-gap-{}-{}",
        std::process::id(),
        origin.base.rsplit(':').next().unwrap()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let tracks = [Rendition {
        kind: "SUBTITLES".into(),
        group_id: "subs".into(),
        name: "English".into(),
        language: "en".into(),
        uri: Some(format!("{}/live.m3u8", origin.base)),
        default: true,
        autoselect: true,
    }];
    let mut session = LiveSubSession::load(&root, &tracks);
    session.capture(&HashMap::new(), "", &root, &control);
    assert_eq!(session.tracks[0].discontinuity_sequence, Some(2));
    let mut session = LiveSubSession::load(&root, &tracks);
    session.capture(&HashMap::new(), "", &root, &control);
    assert_eq!(session.tracks[0].count, 2);
    assert!(!session.tracks[0].segments[1].discontinuity);
    let published = session.publish(&root, Some(0));
    let merged = fs::read_to_string(&published[0]).unwrap();
    assert!(
        merged.contains("26:30:44.718 --> 26:30:45.718\nafter"),
        "{merged}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn live_subtitle_preserves_pending_discontinuity_when_first_segment_after_boundary_fails() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let before_wrap = (1u64 << 33) - 90_000;
    let seg0 = format!(
        "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{before_wrap}\n\n00:00:00.000 --> 00:00:01.000\nBefore boundary\n"
    );
    let seg2 = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n00:00:00.000 --> 00:00:01.000\nAfter transient failure\n";
    let playlist = "#EXTM3U\n\
        #EXT-X-VERSION:7\n\
        #EXT-X-TARGETDURATION:4\n\
        #EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:4.0,\n\
        seg0.vtt\n\
        #EXT-X-DISCONTINUITY\n\
        #EXTINF:4.0,\n\
        seg1-broken.vtt\n\
        #EXTINF:4.0,\n\
        seg2.vtt\n";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seg0_bytes = seg0.into_bytes();
    let seg2_bytes = seg2.as_bytes().to_vec();
    let pl_bytes = playlist.as_bytes().to_vec();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !srv_stop.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("");
                    match path {
                        "/live.m3u8" => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                pl_bytes.len()
                            );
                            let _ = stream.write_all(&pl_bytes);
                        }
                        "/seg0.vtt" => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                seg0_bytes.len()
                            );
                            let _ = stream.write_all(&seg0_bytes);
                        }
                        "/seg2.vtt" => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                seg2_bytes.len()
                            );
                            let _ = stream.write_all(&seg2_bytes);
                        }
                        _ => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let root = std::env::temp_dir().join(format!(
        "hls-sub-discont-retry-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let track = Rendition {
        kind: "SUBTITLES".into(),
        group_id: "subs".into(),
        name: "English".into(),
        language: "en".into(),
        uri: Some(format!("http://{addr}/live.m3u8")),
        default: true,
        autoselect: true,
    };
    let mut session = LiveSubSession::load(&root, std::slice::from_ref(&track));
    session.capture(&HashMap::new(), "", &root, &control);
    stop.store(true, std::sync::atomic::Ordering::Release);
    let _ = server.join();

    let published = session.publish(&root, Some(0));
    assert_eq!(published.len(), 1);
    let merged = fs::read_to_string(&published[0]).unwrap();
    assert!(
        merged.contains("26:30:42.718 --> 26:30:43.718\nBefore boundary"),
        "pre-discontinuity segment timestamp wrong:\n{merged}"
    );
    assert!(
        merged.contains("00:00:01.000 --> 00:00:02.000\nAfter transient failure"),
        "discontinuity must carry over to seg2 after seg1 fails instead of triggering 33-bit wraparound:\n{merged}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_window_that_slid_past_unfetched_segments_marks_a_gap() {
    let entry = |sequence: u64| TimelineEntry {
        identity: format!("id-{sequence}"),
        uri: format!("http://cdn.test/s{sequence}.ts"),
        media_sequence: sequence,
        part_index: None,
        path: PathBuf::from(format!("{sequence:06}.ts")),
        duration: 2.0,
        discontinuity: false,
        init_map_path: None,
    };
    let mut timeline = LiveTimeline {
        entries: vec![entry(4), entry(5)],
        next_slot: 2,
        ..Default::default()
    };
    let contiguous = parse_playlist(
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:6\n#EXTINF:2,\ns6.ts\n#EXTINF:2,\ns7.ts\n",
        "http://cdn.test/live.m3u8",
    )
    .unwrap();
    timeline.observe_playlist(&contiguous);
    assert!(!timeline.pending_epoch_discontinuity);
    let slid = parse_playlist(
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:9\n#EXTINF:2,\ns9.ts\n#EXTINF:2,\ns10.ts\n",
        "http://cdn.test/live.m3u8",
    )
    .unwrap();
    timeline.observe_playlist(&slid);
    assert!(timeline.pending_epoch_discontinuity);
    assert_eq!(timeline.sequence_offset, 0);
}

#[test]
fn ad_policy_removes_only_breaks_with_a_stated_end() {
    let ads = |text: &str| -> Vec<bool> {
        parse_playlist(text, "https://cdn.test/live.m3u8")
            .unwrap()
            .segments
            .iter()
            .map(|segment| segment.is_ad)
            .collect()
    };
    // Ad-looking paths are programme content without a cue.
    assert_eq!(
        ads("#EXTM3U\n#EXTINF:4,\nads/promo.ts\n#EXTINF:4,\npreroll.ts\n"),
        [false, false]
    );
    // A CUE-OUT with neither duration nor CUE-IN is not cut.
    assert_eq!(
        ads("#EXTM3U\n#EXTINF:4,\na.ts\n#EXT-X-CUE-OUT\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n"),
        [false, false, false]
    );
    // Paired CUE-OUT/CUE-IN without a duration is cut between the two.
    assert_eq!(
        ads("#EXTM3U\n#EXTINF:4,\na.ts\n#EXT-X-CUE-OUT\n#EXTINF:4,\nb.ts\n#EXT-X-CUE-IN\n#EXTINF:4,\nc.ts\n"),
        [false, true, false]
    );
    // A CUE-OUT duration caps the break when the CUE-IN is missing.
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-CUE-OUT:8\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n"),
        [true, true, false]
    );
    // A window that starts inside a break uses the remaining time of CUE-OUT-CONT.
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-CUE-OUT-CONT:ElapsedTime=22,Duration=30\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n"),
        [true, true, false]
    );
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-CUE-OUT-CONT:4/8\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n"),
        [true, false]
    );
    // An interstitial without a duration or resume offset leaves the primary content.
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-DATERANGE:ID=\"i\",CLASS=\"com.apple.hls.interstitial\",X-ASSET-URI=\"ad.m3u8\"\n#EXTINF:4,\na.ts\n"),
        [false]
    );
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-DATERANGE:ID=\"i\",CLASS=\"com.apple.hls.interstitial\",DURATION=4,X-RESUME-OFFSET=0\n#EXTINF:4,\na.ts\n"),
        [false]
    );
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-DATERANGE:ID=\"i\",CLASS=\"com.apple.hls.interstitial\",DURATION=4\n#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n"),
        [true, false]
    );
    // SCTE35-OUT without a duration waits for the IN tag with the same ID.
    assert_eq!(
        ads("#EXTM3U\n#EXTINF:4,\na.ts\n#EXT-X-DATERANGE:ID=\"s1\",SCTE35-OUT=0xFC\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n"),
        [false, false, false]
    );
    assert_eq!(
        ads("#EXTM3U\n#EXTINF:4,\na.ts\n#EXT-X-DATERANGE:ID=\"s1\",SCTE35-OUT=0xFC\n#EXTINF:4,\nb.ts\n#EXT-X-DATERANGE:ID=\"s1\",SCTE35-IN=0xFC\n#EXTINF:4,\nc.ts\n"),
        [false, true, false]
    );
    // SCTE35-IN alone, or an IN for another ID, removes nothing.
    assert_eq!(
        ads("#EXTM3U\n#EXT-X-DATERANGE:ID=\"s2\",SCTE35-IN=0xFC\n#EXTINF:4,\na.ts\n"),
        [false]
    );
    // START-DATE is placed by program date-time.
    assert_eq!(
        ads(concat!(
            "#EXTM3U\n",
            "#EXT-X-DATERANGE:ID=\"s3\",START-DATE=\"2026-12-05T10:00:04Z\",PLANNED-DURATION=4,SCTE35-OUT=0xFC\n",
            "#EXT-X-PROGRAM-DATE-TIME:2026-12-05T10:00:00.000Z\n",
            "#EXTINF:4,\na.ts\n#EXTINF:4,\nb.ts\n#EXTINF:4,\nc.ts\n",
        )),
        [false, true, false]
    );
}

#[test]
fn program_date_time_is_carried_forward_by_segment_durations() {
    let playlist = parse_playlist(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nundated.ts\n#EXT-X-PROGRAM-DATE-TIME:2026-12-05T10:00:00.500Z\n#EXTINF:4,\na.ts\n#EXTINF:2.5,\nb.ts\n#EXTINF:4,\nc.ts\n",
        "https://cdn.test/live.m3u8",
    )
    .unwrap();
    let dates: Vec<_> = playlist
        .segments
        .iter()
        .map(|segment| segment.program_date_time)
        .collect();
    let start = crate::media::parse_rfc3339_seconds("2026-12-05T10:00:00.500Z").unwrap();
    assert_eq!(
        dates,
        [None, Some(start), Some(start + 4.0), Some(start + 6.5)]
    );
}

#[test]
fn live_sub_session_load_saved_restores_persisted_tracks_without_master_playlist() {
    let root = std::env::temp_dir().join(format!(
        "hls-live-subs-load-saved-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let sub_cache = root.join("live-subtitles").join("zh");
    fs::create_dir_all(&sub_cache).unwrap();
    fs::write(
        sub_cache.join("00000000.vtt"),
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n已录制字幕\n",
    )
    .unwrap();
    fs::write(
        root.join("live_subtitles.json"),
        serde_json::json!({
            "tracks": [{
                "key": "zh",
                "language": "zh",
                "name": "中文",
                "uri": "https://cdn.test/sub.m3u8",
                "count": 1,
                "seen": ["s0"],
                "segments": [{ "init_map_file": null, "discontinuity": false }]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let session = LiveSubSession::load_saved(&root);
    assert_eq!(session.tracks.len(), 1);
    let published = session.publish(&root, None);
    assert_eq!(published.len(), 1);
    let text = fs::read_to_string(&published[0]).unwrap();
    assert!(text.contains("已录制字幕"), "{text}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn finish_before_playlist_on_resumed_live_hls_preserves_saved_subtitles_and_audio_playlist() {
    let root = std::env::temp_dir().join(format!(
        "hls-live-finish-before-playlist-saved-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let seg_dir = root.join("segments");
    let audio_seg_dir = root.join("audio").join("segments");
    let sub_cache = root.join("live-subtitles").join("en");
    fs::create_dir_all(&seg_dir).unwrap();
    fs::create_dir_all(&audio_seg_dir).unwrap();
    fs::create_dir_all(&sub_cache).unwrap();
    let vseg = seg_dir.join("00000000.ts");
    let aseg = audio_seg_dir.join("00000000.ts");
    fs::write(&vseg, b"VIDEO-SAVED-0").unwrap();
    fs::write(&aseg, b"AUDIO-SAVED-0").unwrap();
    fs::write(
        root.join("live_state.json"),
        serde_json::json!({
            "version": 2,
            "sequence_offset": 0,
            "pending_epoch_discontinuity": false,
            "first_program_date": 100.0,
            "segments": [{
                "identity": "v0",
                "uri": "https://cdn.test/v0.ts",
                "media_sequence": 0,
                "path": "00000000.ts",
                "duration": 2.0,
                "discontinuity": false
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        root.join("audio").join("live_state.json"),
        serde_json::json!({
            "version": 2,
            "sequence_offset": 0,
            "pending_epoch_discontinuity": false,
            "first_program_date": 100.0,
            "segments": [{
                "identity": "a0",
                "uri": "https://cdn.test/a0.ts",
                "media_sequence": 0,
                "path": "00000000.ts",
                "duration": 2.0,
                "discontinuity": false
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        sub_cache.join("00000000.vtt"),
        "WEBVTT\n\n00:00:00.500 --> 00:00:01.500\nSaved Caption\n",
    )
    .unwrap();
    fs::write(
        root.join("live_subtitles.json"),
        serde_json::json!({
            "tracks": [{
                "key": "en",
                "language": "en",
                "name": "English",
                "uri": "https://cdn.test/en.m3u8",
                "count": 1,
                "seen": ["sub0"],
                "segments": [{ "init_map_file": null, "discontinuity": false }]
            }]
        })
        .to_string(),
    )
    .unwrap();

    // Control already requests "finish" before master playlist even loads (server returns 503).
    let control = root.join("control");
    fs::write(&control, "finish").unwrap();
    let origin = super::super::harness::serve_dynamic(Arc::new(|_, _| None));
    let _ = download_hls_with(
        &format!("{}/master.m3u8", origin.base),
        &HashMap::new(),
        "",
        &root,
        &control,
        HlsDownloadOptions {
            live: true,
            download_subtitles: true,
            remux_ts_to_mp4: false,
            ..HlsDownloadOptions::default()
        },
    );
    // Even if FFmpeg isn't available to mux the fake TS bytes, the saved audio timeline must
    // have been loaded and materialized into audio/local.m3u8 (not silently skipped).
    let audio_local = fs::read_to_string(root.join("audio").join("local.m3u8"))
        .expect("saved live audio playlist must be materialized before merge");
    assert!(audio_local.contains("00000000.ts"), "{audio_local}");
    let _ = fs::remove_dir_all(root);
}
