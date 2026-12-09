use super::*;

#[test]
fn player_frames_reject_truncation_oversize_and_invalid_utf8() {
    let mut valid = std::io::Cursor::new(b"{\"ok\":true}\n{\"ok\":false}\n");
    assert_eq!(
        read_player_frame(&mut valid).unwrap().unwrap(),
        "{\"ok\":true}\n"
    );
    assert_eq!(
        read_player_frame(&mut valid).unwrap().unwrap(),
        "{\"ok\":false}\n"
    );
    assert!(read_player_frame(&mut valid).unwrap().is_none());
    for bytes in [
        b"{\"ok\":true}".to_vec(),
        vec![b'x'; PLAYER_FRAME_LIMIT + 1],
        vec![0xff, b'\n'],
    ] {
        assert!(read_player_frame(&mut std::io::Cursor::new(bytes)).is_err());
    }
}

#[test]
fn null_backend_accepts_embed_and_rejects_invalid_controls() {
    let _guard = TEST_PLAYER_ENV.lock().unwrap();
    let previous = std::env::var_os("HLS_V7_PLAYER_NULL");
    std::env::set_var("HLS_V7_PLAYER_NULL", "1");
    let player = Player::default();
    player
        .play("http://127.0.0.1:9/media/task-1", "测试影片")
        .unwrap();
    player.pause(true).unwrap();
    player.set_speed(1.5).unwrap();
    player.set_audio_track("1").unwrap();
    player.set_subtitle_track("2").unwrap();
    assert!(player.set_audio_track("bad").is_err());
    player.set_fullscreen(true).unwrap();
    player.set_pip(true).unwrap();
    player.set_pip(false).unwrap();
    player.attach_embed_hwnd(42, 0, 48, 720, 220).unwrap();
    player.seek_absolute(37.5).unwrap();
    assert!(player.seek_absolute(f64::NAN).is_err());
    assert!(player.seek_absolute(-1.0).is_err());
    player.set_subtitle_track("no").unwrap();
    assert!(quote_mpv("http://127.0.0.1/a.mp4; run calc")
        .unwrap()
        .starts_with('"'));
    assert!(quote_mpv("http://127.0.0.1/a\nrun").is_err());
    match previous {
        Some(value) => std::env::set_var("HLS_V7_PLAYER_NULL", value),
        None => std::env::remove_var("HLS_V7_PLAYER_NULL"),
    }
}

#[test]
fn null_backend_reports_unavailable_metadata_instead_of_fake_progress() {
    let _guard = TEST_PLAYER_ENV.lock().unwrap();
    let previous = std::env::var_os("HLS_V7_PLAYER_NULL");
    std::env::set_var("HLS_V7_PLAYER_NULL", "1");
    let metadata = Player::default().metadata();
    assert!(!metadata.position_available);
    assert_eq!(metadata.position_seconds, 0.0);
    assert_eq!(metadata.duration_seconds, 0.0);
    assert_eq!(metadata.audio_tracks, 0);
    assert_eq!(metadata.subtitle_tracks, 0);
    match previous {
        Some(value) => std::env::set_var("HLS_V7_PLAYER_NULL", value),
        None => std::env::remove_var("HLS_V7_PLAYER_NULL"),
    }
}

#[test]
fn mpv_options_and_property_queries_reject_interior_nul_and_require_free() {
    let (opt, val) = mpv_option_cstrings("title", PLAYER_WINDOW_TITLE).unwrap();
    assert_eq!(opt.to_str().unwrap(), "title");
    assert_eq!(val.to_str().unwrap(), PLAYER_WINDOW_TITLE);

    assert!(mpv_option_cstrings("bad\0name", "yes").is_err());
    assert!(mpv_option_cstrings("title", "bad\0value").is_err());
    assert!(quote_mpv("C:\\video\0injected.mp4").is_err());

    unsafe extern "C" fn panic_getter(_: *mut c_void, _: *const c_char) -> *mut c_char {
        panic!("mpv_get_property_string must not be invoked when mpv_free is absent");
    }
    unsafe extern "C" fn noop_cmd(_: *mut c_void, _: *const c_char) -> i32 {
        0
    }
    unsafe extern "C" fn noop_term(_: *mut c_void) {}
    unsafe extern "C" fn noop_wait(_: *mut c_void, _: f64) -> *const MpvEvent {
        std::ptr::null()
    }
    let session = MpvSession {
        #[cfg(windows)]
        module: std::ptr::null_mut(),
        handle: std::ptr::null_mut(),
        command_string: noop_cmd,
        terminate: noop_term,
        get_property_string: Some(panic_getter),
        free: None,
        wait_event: noop_wait,
    };
    assert_eq!(property_string(&session, "time-pos"), None);
}
