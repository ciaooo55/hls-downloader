use super::*;

#[test]
fn download_cast_range_reads_survive_publication_and_cache_removal() {
    use std::io::{BufRead, BufReader};
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../.tool-cache/test-tmp")
        .join(format!("cast-range-{}", random_mount_token()));
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let payload = cache.join("payload.downloading");
    let published = root.join("video.mp4");
    std::fs::write(&payload, b"ABCDEFGH").unwrap();
    std::fs::write(cache.join("control"), "run").unwrap();
    std::fs::write(
        cache.join("native-engine.ranges.json"),
        r#"{"total":8,"ranges":[[0,3]]}"#,
    )
    .unwrap();
    let server = MediaServer::start_local().unwrap();
    server.mount_growing("cast-range", cache.clone(), payload.clone(), 8);
    assert!(server.uses_download_cache(&cache));
    let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    client
        .write_all(b"GET /media/cast-range HTTP/1.1\r\nRange: bytes=0-7\r\n\r\n")
        .unwrap();
    let mut reader = BufReader::new(client);
    let mut header = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        header.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    assert!(header.starts_with("HTTP/1.1 206"));
    let mut first = [0; 4];
    reader.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"ABCD");
    std::fs::rename(payload, &published).unwrap();
    assert!(!server.complete_download(&cache, &published));
    assert!(!server.uses_download_cache(&cache));
    std::fs::remove_dir_all(&cache).unwrap();
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).unwrap();
    assert_eq!(
        rest, b"EFGH",
        "the existing reader must follow the published file"
    );
    let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    client
        .write_all(b"GET /media/cast-range HTTP/1.1\r\nRange: bytes=2-5\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert!(response.starts_with(b"HTTP/1.1 206"));
    assert!(response.ends_with(b"CDEF"));
    assert!(!cache.exists());
    std::fs::remove_file(&published).unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    client
        .write_all(b"GET /media/cast-range HTTP/1.1\r\nRange: bytes=0-3\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert!(response.starts_with(b"HTTP/1.1 404"));
    assert!(server.unmount("cast-range"));
    drop(reader);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn slow_readers_fill_connection_limit_then_time_out_and_release_slots() {
    let root = std::env::temp_dir().join(format!(
        "hls-slow-readers-{}-{}",
        std::process::id(),
        random_mount_token()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("large.bin");
    File::create(&file)
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    let server = MediaServer::start_local().unwrap();
    server.mount("large", file);
    let address = ("127.0.0.1", server.bound_port());
    let mut clients = Vec::new();
    for _ in 0..MAX_MEDIA_CONNECTIONS {
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(b"GET /media/large HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8];
            assert_eq!(client.read(&mut byte).unwrap(), 1);
            header.push(byte[0]);
            assert!(header.len() < REQUEST_HEADER_LIMIT);
        }
        assert!(header.starts_with(b"HTTP/1.1 200"));
        clients.push(client);
    }
    let request = b"GET /media/large HTTP/1.1\r\nRange: bytes=0-0\r\n\r\n";
    let mut rejected = TcpStream::connect(address).unwrap();
    rejected
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .unwrap();
    let _ = rejected.write_all(request);
    match rejected.read(&mut [0u8; 1]) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("over-limit connection was not rejected: {other:?}"),
    }
    // 保持所有慢读取连接打开；必须由服务端写超时归还槽位。
    let deadline = std::time::Instant::now() + WRITE_TIMEOUT + std::time::Duration::from_secs(4);
    loop {
        let mut probe = TcpStream::connect(address).unwrap();
        probe
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let _ = probe.write_all(request);
        let mut response = Vec::new();
        if probe.read_to_end(&mut response).is_ok() && response.starts_with(b"HTTP/1.1 206") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "slow readers retained every connection slot"
        );
        thread::sleep(std::time::Duration::from_millis(25));
    }
    drop(server);
    drop(clients);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn trickled_headers_cannot_extend_the_absolute_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (finished, result) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        finished.send(read_request_headers(&mut stream)).unwrap();
    });
    let started = std::time::Instant::now();
    client.write_all(b"GET / HTTP/1.1\r\nX-Slow: ").unwrap();
    loop {
        match result.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(value) => {
                assert!(value.unwrap_err().contains("timed out"));
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                assert!(started.elapsed() < std::time::Duration::from_secs(4));
                let _ = client.write_all(b"x");
            }
            Err(error) => panic!("header worker disconnected: {error}"),
        }
    }
    worker.join().unwrap();
}

#[test]
fn dropping_server_closes_pending_download_clients_and_listener() {
    let root = std::env::temp_dir().join(format!(
        "hls-server-drop-{}-{}",
        std::process::id(),
        random_mount_token()
    ));
    std::fs::create_dir_all(root.join("segments")).unwrap();
    std::fs::write(root.join("control"), "run").unwrap();
    let server = MediaServer::start_local().unwrap();
    server.mount_downloading("pending", root.clone());
    let address = ("127.0.0.1", server.bound_port());
    let mut client = TcpStream::connect(address).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    client
        .write_all(b"GET /media/pending/segments/000042.ts HTTP/1.1\r\n\r\n")
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while crate::media::preview::priority_file(&root).is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "pending request never entered handler"
        );
        thread::yield_now();
    }
    drop(server);
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while TcpStream::connect(address).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "media listener survived its owner"
        );
        thread::yield_now();
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn media_connections_are_bounded_and_release_slots_after_concurrent_use() {
    let active = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(std::sync::Barrier::new(MAX_MEDIA_CONNECTIONS + 1));
    let release = Arc::new(std::sync::Barrier::new(MAX_MEDIA_CONNECTIONS + 1));
    let workers: Vec<_> = (0..MAX_MEDIA_CONNECTIONS)
        .map(|_| {
            let active = Arc::clone(&active);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            thread::spawn(move || {
                let _slot = MediaConnectionSlot::claim(&active).unwrap();
                entered.wait();
                release.wait();
            })
        })
        .collect();
    entered.wait();
    let full = MediaConnectionSlot::claim(&active).is_none();
    release.wait();
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(full);
    assert_eq!(active.load(Ordering::Relaxed), 0);
    assert!(MediaConnectionSlot::claim(&active).is_some());
}

#[test]
fn thumbnails_do_not_download_missing_segments_or_sparse_ranges() {
    let root = std::env::temp_dir().join(format!(
        "hls-thumbnail-readonly-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("segments")).unwrap();
    std::fs::write(root.join("control"), "run").unwrap();
    let payload = root.join("payload.downloading");
    std::fs::write(&payload, b"AB\0\0\0\0\0\0").unwrap();
    std::fs::write(
        root.join("native-engine.ranges.json"),
        r#"{"total":8,"ranges":[[0,1]]}"#,
    )
    .unwrap();
    let server = MediaServer::start_local().unwrap();
    server.mount_downloading("segments", root.clone());
    server.mount_growing("bytes", root.clone(), payload, 8);
    for (path, range) in [("segments/segments/000042.jpeg", "0-7"), ("bytes", "4-7")] {
        let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        write!(
            client,
            "GET /media/{path} HTTP/1.1\r\nX-HLS-Thumbnail: 1\r\nRange: bytes={range}\r\n\r\n"
        )
        .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 503"));
    }
    assert!(!root.join("playback-priority").exists());
    assert!(!root.join("playback-byte-priority").exists());
    server.unmount("segments");
    server.unmount("bytes");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn downloading_segment_waits_for_verified_completion_and_requests_priority() {
    let root = std::env::temp_dir().join(format!(
        "hls-pending-fragment-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("segments")).unwrap();
    std::fs::write(root.join("control"), "run").unwrap();
    let file = root.join("segments/000042.jpeg");
    std::fs::write(&file, b"partial").unwrap();
    let server = MediaServer::start_local().unwrap();
    server.mount_downloading("pending", root.clone());
    let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    client
        .write_all(b"GET /media/pending/segments/000042.jpeg HTTP/1.1\r\nRange: bytes=0-7\r\n\r\n")
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while crate::media::preview::priority_file(&root).as_ref() != Some(&file) {
        assert!(
            std::time::Instant::now() < deadline,
            "player did not request the missing fragment"
        );
        thread::yield_now();
    }
    client.set_nonblocking(true).unwrap();
    assert_eq!(
        client.peek(&mut [0u8; 1]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    client.set_nonblocking(false).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    std::fs::write(&file, b"complete fragment").unwrap();
    crate::media::preview::mark_ready(&root, &file).unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 206"));
    assert!(response.ends_with(b"complete"));
    server.unmount("pending");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn sparse_file_playback_never_returns_undownloaded_holes() {
    let root = std::env::temp_dir().join(format!(
        "hls-sparse-playback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("payload.downloading");
    std::fs::write(&path, b"AB\0\0\0\0\0\0").unwrap();
    std::fs::write(root.join("control"), "run").unwrap();
    std::fs::write(
        root.join("native-engine.ranges.json"),
        r#"{"total":8,"ranges":[[0,1]]}"#,
    )
    .unwrap();
    let server = MediaServer::start_local().unwrap();
    server.mount_growing("growing", root.clone(), path.clone(), 8);
    let mut client = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    client
        .write_all(b"GET /media/growing HTTP/1.1\r\nRange: bytes=4-7\r\n\r\n")
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::fs::read_to_string(root.join("playback-byte-priority"))
        .ok()
        .as_deref()
        != Some("4")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "player did not request the missing byte range"
        );
        thread::yield_now();
    }
    client.set_nonblocking(true).unwrap();
    assert_eq!(
        client.peek(&mut [0u8; 1]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    client.set_nonblocking(false).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(4)).unwrap();
    file.write_all(b"WXYZ").unwrap();
    file.sync_all().unwrap();
    drop(file);
    std::fs::write(
        root.join("native-engine.ranges.json"),
        r#"{"total":8,"ranges":[[0,1],[4,7]]}"#,
    )
    .unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert!(String::from_utf8_lossy(&response).contains("Content-Range: bytes 4-7/8"));
    assert!(response.ends_with(b"WXYZ"));
    server.unmount("growing");
    std::fs::remove_dir_all(root).unwrap();
}
use std::io::{Read, Write};

#[test]
fn serves_range_from_local_file() {
    let server = MediaServer::start().unwrap();
    let dir = std::env::temp_dir().join(format!("hls-play-{}", std::process::id()));
    fs_create(&dir);
    let file = dir.join("a.bin");
    std::fs::write(&file, b"0123456789").unwrap();
    server.mount("task-1", file);
    let mut stream = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    stream
        .write_all(b"GET /media/task-1?cache=1 HTTP/1.1\r\nrange: bytes=2-5\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("206"));
    assert!(text.contains("2345"));
    assert!(server
        .cast_url_for("task-1", "192.168.2.6")
        .ends_with("/media/task-1/file.bin"));
    let mut cast_stream = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    cast_stream
        .write_all(b"GET /media/task-1/file.bin HTTP/1.1\r\n\r\n")
        .unwrap();
    let mut cast_body = Vec::new();
    cast_stream.read_to_end(&mut cast_body).unwrap();
    assert!(String::from_utf8_lossy(&cast_body).contains("0123456789"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn fragmented_mixed_case_range_is_served() {
    let server = MediaServer::start().unwrap();
    let dir = std::env::temp_dir().join(format!("hls-play-split-range-{}", std::process::id()));
    fs_create(&dir);
    let file = dir.join("a.bin");
    std::fs::write(&file, b"0123456789").unwrap();
    server.mount("task-split", file);
    let mut stream = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    stream
        .write_all(b"GET /media/task-split HTTP/1.1\r\nHost: localhost\r\n")
        .unwrap();
    stream.flush().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    stream.write_all(b"Range: Bytes=2-5\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("206"));
    assert!(text.contains("2345"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn unmount_revokes_media_url() {
    let server = MediaServer::start().unwrap();
    let dir = std::env::temp_dir().join(format!("hls-play-unmount-{}", std::process::id()));
    fs_create(&dir);
    let file = dir.join("a.bin");
    std::fs::write(&file, b"0123456789").unwrap();
    server.mount("temporary", file);
    assert!(server.unmount("temporary"));
    assert!(!server.unmount("temporary"));
    let mut stream = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    stream
        .write_all(b"GET /media/temporary HTTP/1.1\r\nRange: bytes=0-1\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 404"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn path_components_reject_windows_aliases() {
    for relative in [
        "segments/.. /file",
        "audio/NUL.ts",
        "segments/COM1",
        "audio/track.",
    ] {
        assert!(safe_join(Path::new("root"), relative).is_none());
    }
}

#[test]
fn ranges_require_unsigned_decimal_bounds() {
    assert_eq!(parse_range("+1-3", 10), None);
    assert_eq!(parse_range("1-3/10", 10), None);
    assert_eq!(parse_range("1-18446744073709551616", 10), None);
    assert_eq!(parse_range("-2", 10), Some((8, 9)));
}

#[test]
fn unsatisfiable_range_is_416() {
    let server = MediaServer::start().unwrap();
    let dir = std::env::temp_dir().join(format!("hls-play-416-{}", std::process::id()));
    fs_create(&dir);
    let file = dir.join("a.bin");
    std::fs::write(&file, b"0123456789").unwrap();
    server.mount("task-1", file);
    let mut stream = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    stream
        .write_all(b"GET /media/task-1 HTTP/1.1\r\nRange: bytes=99-200\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("416"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn serves_playlist_siblings_and_rejects_traversal() {
    let server = MediaServer::start().unwrap();
    let dir = std::env::temp_dir().join(format!("hls-play-dir-{}", std::process::id()));
    fs_create(&dir);
    std::fs::write(dir.join("preview.m3u8"), b"#EXTM3U\nseg-0000.m4s\n").unwrap();
    std::fs::write(dir.join("seg-0000.m4s"), b"frag").unwrap();
    server.mount_downloading("dash-1", dir.clone());
    crate::media::preview::mark_ready(&dir, &dir.join("seg-0000.m4s")).unwrap();
    let mut playlist = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    playlist
        .write_all(b"GET /media/dash-1/preview.m3u8 HTTP/1.1\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    playlist.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("#EXTM3U"));
    let mut head = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    head.write_all(b"HEAD /media/dash-1/seg-0000.m4s HTTP/1.1\r\nRange: bytes=1-2\r\n\r\n")
        .unwrap();
    buf.clear();
    head.read_to_end(&mut buf).unwrap();
    assert!(buf.starts_with(b"HTTP/1.1 206"));
    assert!(String::from_utf8_lossy(&buf).contains("Content-Length: 2\r\n"));
    assert!(buf.ends_with(b"\r\n\r\n"));
    let mut segment = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    segment
        .write_all(b"GET /media/dash-1/seg-0000.m4s?cache=1 HTTP/1.1\r\n\r\n")
        .unwrap();
    buf.clear();
    segment.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("frag"));
    let mut traversal = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    traversal
        .write_all(b"GET /media/dash-1/../secret HTTP/1.1\r\n\r\n")
        .unwrap();
    buf.clear();
    traversal.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).contains("404"));
    let mut tvbox = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    tvbox
        .write_all(b"GET /tvbox/dash-1?cache=1 HTTP/1.1\r\nHost: evil.example\r\n\r\n")
        .unwrap();
    buf.clear();
    tvbox.read_to_end(&mut buf).unwrap();
    let tvbox_body = String::from_utf8_lossy(&buf);
    assert!(tvbox_body.contains("\"url\""));
    assert!(!tvbox_body.contains("evil.example"));
    assert!(tvbox_body.contains("127.0.0.1"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn mount_tokens_are_not_sequential_task_ids() {
    let first = random_mount_token();
    let second = random_mount_token();
    assert_ne!(first, second);
    assert!(first.starts_with('m'));
    assert!(!first.starts_with("task-"));
    assert_eq!(first.len(), 33);
}

#[test]
fn downloading_mount_allows_audio_preview_and_multi_period_init_and_unblocks_on_unmount() {
    let server = MediaServer::start_local().unwrap();
    let dir = std::env::temp_dir().join(format!("hls-play-downloading-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    fs_create(&dir.join("audio"));
    std::fs::write(dir.join("control"), "run").unwrap();
    std::fs::write(
        dir.join("audio/preview-audio.m3u8"),
        "#EXTM3U\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    let init_seg = dir.join("seg-0002-init.mp4");
    std::fs::write(&init_seg, b"ftypmoov").unwrap();
    crate::media::preview::mark_ready(&dir, &init_seg).unwrap();
    server.mount_downloading("dl-1", dir.clone());

    let mut audio_pl = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    audio_pl
        .write_all(b"GET /media/dl-1/audio/preview-audio.m3u8 HTTP/1.1\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    audio_pl.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"));

    let mut init_req = TcpStream::connect(("127.0.0.1", server.bound_port())).unwrap();
    init_req
        .write_all(b"GET /media/dl-1/seg-0002-init.mp4 HTTP/1.1\r\n\r\n")
        .unwrap();
    buf.clear();
    init_req.read_to_end(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"));
    assert!(buf.ends_with(b"ftypmoov"));

    // Request an unready segment and verify unmount interrupts the 45s wait immediately.
    let port = server.bound_port();
    let started = std::time::Instant::now();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        stream
            .write_all(b"GET /media/dl-1/segments/000099.ts HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    });
    thread::sleep(std::time::Duration::from_millis(120));
    assert!(server.unmount("dl-1"));
    let response = client.join().unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "unmount must abort downloading wait promptly: {:?}",
        started.elapsed()
    );
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");

    // Growing mount must also abort wait promptly on unmount without holding the file handle.
    let growing_file = dir.join("growing.bin");
    std::fs::write(&growing_file, b"").unwrap();
    server.mount_growing("grow-1", dir.clone(), growing_file.clone(), 4096);
    let started = std::time::Instant::now();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        stream
            .write_all(b"GET /media/grow-1 HTTP/1.1\r\nRange: bytes=0-63\r\n\r\n")
            .unwrap();
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    });
    thread::sleep(std::time::Duration::from_millis(120));
    assert!(server.unmount("grow-1"));
    let response = client.join().unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "unmount must abort growing wait promptly: {:?}",
        started.elapsed()
    );
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    let _ = std::fs::remove_dir_all(dir);
}

fn fs_create(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
}
