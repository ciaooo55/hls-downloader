use super::*;
use std::sync::Mutex;

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn parses_sftp_and_rejects_host_key_change() {
    let _guard = env_lock();
    let target = parse_sftp_url("sftp://lee@nas.local:2222/video/a.mp4").unwrap();
    assert_eq!(target.host, "nas.local");
    assert_eq!(target.port, 2222);
    assert_eq!(target.path, "/video/a.mp4");
    assert_eq!(
        target.resource_key(),
        "sftp://lee@nas.local:2222/video/a.mp4"
    );
    assert!(target.password.is_empty());
    assert!(parse_sftp_url("sftp://lee@nas.local/video/").is_err());
    assert!(parse_sftp_url("sftp://-oProxyCommand=notepad@nas.local/a.bin").is_err());
    assert!(parse_sftp_url("sftp://lee@-oleak.example/a.bin").is_err());
    let dir = std::env::temp_dir().join(format!("hls-sftp-{}", std::process::id()));
    std::env::set_var("HLS_V7_DATA_DIR", &dir);
    tofu_record("nas.local", 2222, "abc").unwrap();
    let error = tofu_record("nas.local", 2222, "xyz").unwrap_err();
    assert!(error.contains("密钥") || error.contains("changed"));
    assert!(tofu_record("nas.local", 2222, "pending")
        .unwrap_err()
        .contains("missing"));
    let _ = fs::remove_dir_all(dir);
    std::env::remove_var("HLS_V7_DATA_DIR");
}

#[test]
fn parses_password_userinfo_without_echoing_it() {
    let target = parse_sftp_url("sftp://lee:p%40ss@nas.local/pub/a.bin").unwrap();
    assert_eq!(target.user, "lee");
    assert_eq!(target.password, "p@ss");
    assert_eq!(target.port, 22);
    let debug = format!("{target:?}");
    assert!(debug.contains("***"));
    assert!(!debug.contains("p@ss"));
    assert!(!target.resource_key().contains("p@ss"));
    let renewed = parse_sftp_url("sftp://lee:renewed@nas.local/pub/a.bin").unwrap();
    assert_eq!(target.resource_key(), renewed.resource_key());
}

#[test]
fn rejects_invalid_explicit_ports() {
    assert!(parse_sftp_url("sftp://lee@nas.local:not-a-port/pub/a.bin").is_err());
    assert!(parse_sftp_url("sftp://lee@nas.local:0/pub/a.bin").is_err());
}

#[test]
fn percent_decoding_preserves_utf8_userinfo_and_paths() {
    let encoded =
        parse_sftp_url("sftp://%E6%9D%8E:p%E4%B8%AD@nas.local/%E4%B8%AD%E6%96%87.txt").unwrap();
    assert_eq!(encoded.user, "李");
    assert_eq!(encoded.password, "p中");
    assert_eq!(encoded.path, "/中文.txt");

    let raw = parse_sftp_url("sftp://李@nas.local/中文.txt").unwrap();
    assert_eq!(raw.user, "李");
    assert_eq!(raw.path, "/中文.txt");
}

#[test]
fn resume_requires_matching_identity() {
    let stat = SftpStat {
        size: 100,
        mtime: "10".into(),
    };
    let state = ResumeState {
        version: STATE_VERSION,
        resource_key: "sftp://nas.local:22/a.bin".into(),
        total: 100,
        mtime: "10".into(),
        offset: 40,
    };
    assert_eq!(
        resume_offset(40, &stat, "sftp://nas.local:22/a.bin", &state),
        40
    );
    assert_eq!(
        resume_offset(40, &stat, "sftp://nas.local:22/b.bin", &state),
        0
    );
    // Unsynced bytes after the checkpoint are dropped, not a reason to restart.
    assert_eq!(
        resume_offset(42, &stat, "sftp://nas.local:22/a.bin", &state),
        40
    );
    assert_eq!(
        resume_offset(30, &stat, "sftp://nas.local:22/a.bin", &state),
        0
    );
    let changed = SftpStat {
        size: 100,
        mtime: "11".into(),
    };
    assert_eq!(
        resume_offset(40, &changed, "sftp://nas.local:22/a.bin", &state),
        0
    );
}

#[test]
fn stat_overrun_fails_before_extra_bytes_reach_disk() {
    let root = std::env::temp_dir().join(format!("hls-sftp-stat-limit-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("remote.bin"), b"abc").unwrap();
    let target = parse_sftp_url("sftp://user@nas.local/remote.bin").unwrap();
    let session = FixtureSession { root: root.clone() };
    let output = root.join("out.bin");
    for declared in [0, 2] {
        assert!(transfer_from_session(
            &session,
            &target,
            &output,
            &root.join("control"),
            0,
            declared
        )
        .is_err());
        assert_eq!(fs::metadata(&output).unwrap().len(), 0);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_first_use_pins_only_one_key_and_rejects_a_corrupt_store() {
    let dir = std::env::temp_dir().join(format!("hls-sftp-tofu-lock-{}", std::process::id()));
    let pins = dir.join("known_hosts");
    let barrier = std::sync::Barrier::new(2);
    let attempt = |key: &str| {
        barrier.wait();
        record_host_key(&pins, "nas.local", 22, key).is_ok()
    };
    let accepted = std::thread::scope(|scope| {
        let other = scope.spawn(|| attempt("first"));
        usize::from(attempt("second")) + usize::from(other.join().unwrap())
    });
    assert_eq!(accepted, 1);
    fs::write(&pins, [0xff]).unwrap();
    assert!(record_host_key(&pins, "nas.local", 22, "third").is_err());
    assert_eq!(fs::read(&pins).unwrap(), [0xff]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn keyscan_pins_fingerprint_and_openssh_file() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("hls-sftp-scan-{}", std::process::id()));
    std::env::set_var("HLS_V7_DATA_DIR", &dir);
    std::env::set_var(
        "HLS_V7_SFTP_KEYSCAN",
        "nas.local ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFixtureKeyMaterial\n",
    );
    let ssh_path = pin_remote_host("nas.local", 22).unwrap();
    assert!(ssh_path.is_file());
    let fingerprint =
        parse_keyscan_line("nas.local ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFixtureKeyMaterial")
            .unwrap()
            .1;
    assert!(tofu_record("nas.local", 22, &fingerprint).is_ok());
    std::env::set_var(
        "HLS_V7_SFTP_KEYSCAN",
        "other.local ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtherKeyMaterial\n",
    );
    pin_remote_host("other.local", 22).unwrap();
    let stored = fs::read_to_string(ssh_path).unwrap();
    assert!(stored.contains("nas.local"));
    assert!(stored.contains("other.local"));
    std::env::remove_var("HLS_V7_SFTP_KEYSCAN");
    std::env::remove_var("HLS_V7_DATA_DIR");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn fixture_copy_does_not_spawn_scp() {
    let _guard = env_lock();
    let root = std::env::temp_dir().join(format!("hls-sftp-fix-{}", std::process::id()));
    let src_dir = root.join("video");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.mp4"), b"sftp-bytes").unwrap();
    std::env::set_var("HLS_V7_SFTP_FIXTURE", &root);
    std::env::set_var("HLS_V7_DATA_DIR", root.join("data"));
    let dest = root.join("out").join("a.mp4");
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let size = download_sftp("sftp://lee@nas.local/video/a.mp4", &dest, &control).unwrap();
    assert_eq!(size, 10);
    assert_eq!(fs::read(&dest).unwrap(), b"sftp-bytes");
    std::env::remove_var("HLS_V7_SFTP_FIXTURE");
    std::env::remove_var("HLS_V7_DATA_DIR");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn fixture_seeks_when_resume_identity_matches() {
    let _guard = env_lock();
    let root = std::env::temp_dir().join(format!("hls-sftp-resume-{}", std::process::id()));
    let src_dir = root.join("pub");
    fs::create_dir_all(&src_dir).unwrap();
    let payload = (0u8..80).collect::<Vec<_>>();
    fs::write(src_dir.join("a.bin"), &payload).unwrap();
    std::env::set_var("HLS_V7_SFTP_FIXTURE", &root);
    std::env::set_var("HLS_V7_DATA_DIR", root.join("data"));
    let dest = root.join("out").join("payload.downloading");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, &payload[..30]).unwrap();
    let session = FixtureSession { root: root.clone() };
    let stat = session.stat("/pub/a.bin").unwrap();
    save_state(
        &state_path(&dest),
        &ResumeState {
            version: STATE_VERSION,
            resource_key: "sftp://lee@nas.local:22/pub/a.bin".into(),
            total: stat.size,
            mtime: stat.mtime,
            offset: 30,
        },
    )
    .unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let size = download_sftp("sftp://lee@nas.local/pub/a.bin", &dest, &control).unwrap();
    assert_eq!(size, 80);
    assert_eq!(fs::read(&dest).unwrap(), payload);
    assert!(!state_path(&dest).exists());
    std::env::remove_var("HLS_V7_SFTP_FIXTURE");
    std::env::remove_var("HLS_V7_DATA_DIR");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn fixture_restarts_when_remote_mtime_changes() {
    let _guard = env_lock();
    let root = std::env::temp_dir().join(format!("hls-sftp-id-{}", std::process::id()));
    let src_dir = root.join("pub");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.bin"), b"abcdefghij").unwrap();
    std::env::set_var("HLS_V7_SFTP_FIXTURE", &root);
    std::env::set_var("HLS_V7_DATA_DIR", root.join("data"));
    let dest = root.join("out").join("payload.downloading");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, b"XXXX").unwrap();
    save_state(
        &state_path(&dest),
        &ResumeState {
            version: STATE_VERSION,
            resource_key: "sftp://lee@nas.local:22/pub/a.bin".into(),
            total: 10,
            mtime: "1".into(),
            offset: 4,
        },
    )
    .unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let size = download_sftp("sftp://lee@nas.local/pub/a.bin", &dest, &control).unwrap();
    assert_eq!(size, 10);
    assert_eq!(fs::read(&dest).unwrap(), b"abcdefghij");
    std::env::remove_var("HLS_V7_SFTP_FIXTURE");
    std::env::remove_var("HLS_V7_DATA_DIR");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn changed_account_restarts_instead_of_appending_another_users_file() {
    let root = std::env::temp_dir().join(format!("hls-sftp-account-{}", std::process::id()));
    fs::create_dir_all(root.join("pub")).unwrap();
    fs::write(root.join("pub/a.bin"), b"CCCCDDDD").unwrap();
    let session = FixtureSession { root: root.clone() };
    let stat = session.stat("/pub/a.bin").unwrap();
    let original = parse_sftp_url("sftp://alice:old-password@nas.local/pub/a.bin").unwrap();
    let replacement = parse_sftp_url("sftp://bob:new-password@nas.local/pub/a.bin").unwrap();
    let dest = root.join("payload.downloading");
    fs::write(&dest, b"AAAA").unwrap();
    save_state(
        &state_path(&dest),
        &ResumeState {
            version: STATE_VERSION,
            resource_key: original.resource_key(),
            total: stat.size,
            mtime: stat.mtime,
            offset: 4,
        },
    )
    .unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let bytes = download_with_session(&replacement, &dest, &control, &session).unwrap();
    let actual = fs::read(&dest).unwrap();
    let _ = fs::remove_dir_all(root);
    assert_eq!(bytes, 8);
    assert_eq!(actual, b"CCCCDDDD");
}

#[test]
fn authenticated_proxies_carry_live_ssh_and_sftp() {
    let _guard = env_lock();
    let root = std::env::temp_dir().join(format!("hls-sftp-proxy-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("source.bin"), b"tunneled").unwrap();
    let previous = std::env::var_os("HLS_V7_DATA_DIR");
    std::env::set_var("HLS_V7_DATA_DIR", root.join("data"));
    let server = sftp_loopback::start(root.clone(), "lee", "secret").unwrap();
    for scheme in ["http", "socks5h"] {
        let proxy = crate::proxy_tunnel::tests::TestProxy::start(scheme);
        let url = format!(
            "sftp://lee:secret@origin.invalid:{}/source.bin",
            server.port
        );
        let output = root.join(scheme);
        let size = download_sftp_routed(&url, &output, &root.join("control"), &proxy.url).unwrap();
        assert_eq!(size, 8);
        assert_eq!(fs::read(output).unwrap(), b"tunneled");
        assert_eq!(proxy.ports.lock().unwrap().as_slice(), &[server.port]);
    }
    drop(server);
    if let Some(value) = previous {
        std::env::set_var("HLS_V7_DATA_DIR", value);
    } else {
        std::env::remove_var("HLS_V7_DATA_DIR");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn live_password_stat_seek_and_tofu() {
    let _guard = env_lock();
    let root = std::env::temp_dir().join(format!("hls-sftp-live-{}", std::process::id()));
    let src_dir = root.join("pub");
    fs::create_dir_all(&src_dir).unwrap();
    let payload = (0u8..90).collect::<Vec<_>>();
    fs::write(src_dir.join("a.bin"), &payload).unwrap();
    std::env::remove_var("HLS_V7_SFTP_FIXTURE");
    std::env::set_var("HLS_V7_DATA_DIR", root.join("data"));
    let server = sftp_loopback::start(root.clone(), "lee", "s3cret").expect("loopback");
    let url = format!("sftp://lee:s3cret@127.0.0.1:{}/pub/a.bin", server.port);
    let dest = root.join("out").join("a.bin");
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let size = download_sftp(&url, &dest, &control).unwrap();
    assert_eq!(size, 90);
    assert_eq!(fs::read(&dest).unwrap(), payload);

    fs::write(&dest, &payload[..25]).unwrap();
    let session =
        crate::sftp_live::open_live_session(&parse_sftp_url(&url).unwrap(), None, &control)
            .unwrap();
    let stat = session.stat("/pub/a.bin").unwrap();
    save_state(
        &state_path(&dest),
        &ResumeState {
            version: STATE_VERSION,
            resource_key: format!("sftp://lee@127.0.0.1:{}/pub/a.bin", server.port),
            total: stat.size,
            mtime: stat.mtime,
            offset: 25,
        },
    )
    .unwrap();
    let size = download_sftp(&url, &dest, &control).unwrap();
    assert_eq!(size, 90);
    assert_eq!(fs::read(&dest).unwrap(), payload);

    tofu_record("127.0.0.1", server.port, "wrong-host-key").unwrap_err();
    let pinned = known_hosts_path();
    let existing = fs::read_to_string(&pinned).unwrap_or_default();
    fs::write(&pinned, existing.replace('\n', "\n127.0.0.1:9999 other\n")).ok();
    let mismatch = tofu_record("127.0.0.1", server.port, "another-key").unwrap_err();
    assert!(mismatch.contains("密钥") || mismatch.contains("不匹配"));

    let bad = format!("sftp://lee:nope@127.0.0.1:{}/pub/a.bin", server.port);
    let error = download_sftp(&bad, &root.join("bad.bin"), &control).unwrap_err();
    assert!(
        error.contains("登录失败"),
        "wrong password should fail auth, got {error}"
    );

    drop(server);
    std::env::remove_var("HLS_V7_DATA_DIR");
    let _ = fs::remove_dir_all(root);
}

// The OpenSSH fallback has no `SftpSession`, so the client's own `ls -l`
// output is the only authority it has over the remote entity.  A wrong parse
// here either fails a good download or, worse, accepts a partial or
// mis-targeted one.
#[test]
fn parses_the_size_out_of_an_openssh_ls_line() {
    let line = "-rw-r--r--    0 1000     1000        12345 Sep 24 15:00 /video/a.mp4";
    assert_eq!(parse_ls_size(line, "/video/a.mp4"), Some(12345));
    assert_eq!(parse_ls_size(line, "/video/a.mp"), None);
    // Directories and symlinks are not downloadable entities.
    assert_eq!(
        parse_ls_size(
            "drwxr-xr-x    2 1000     1000         4096 Sep 24 15:00 /video",
            "/video"
        ),
        None
    );
    assert_eq!(
        parse_ls_size(
            "lrwxrwxrwx    1 1000     1000           12 Sep 24 15:00 /video/a.mp4",
            "/video/a.mp4"
        ),
        None
    );
    // A listing that never mentions the requested path must be guessed at by
    // nobody, so the caller fails closed instead of trusting its own bytes.
    assert_eq!(parse_ls_size(line, "/video/other.mp4"), None);
    assert_eq!(
        parse_ls_size(
            "Couldn't stat remote file: No such file or directory",
            "/video/a.mp4"
        ),
        None
    );
}

// `resolve_in` decides which binary actually runs with the user's privileges,
// so its ordering is part of the fix.  The `.exe` preference and the
// first-match-wins rule are pinned here without touching the real environment.
#[test]
fn openssh_resolution_prefers_the_exe_and_the_first_match() {
    let root = std::env::temp_dir().join(format!("hls-which-{}", std::process::id()));
    let first = root.join("first");
    let second = root.join("second");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    // Only the later directory has the tool: the earlier one is skipped.
    fs::write(second.join("sftp.exe"), b"tool").unwrap();
    assert_eq!(
        resolve_in(&[first.clone(), second.clone()], "sftp").as_deref(),
        Some(second.join("sftp.exe").as_path())
    );
    // Now both have it: the first directory wins, and `.exe` beats the bare
    // name inside it even though the bare name is checked first in source.
    fs::write(first.join("sftp"), b"bare").unwrap();
    fs::write(first.join("sftp.exe"), b"exe").unwrap();
    assert_eq!(
        resolve_in(&[first.clone(), second.clone()], "sftp").as_deref(),
        Some(first.join("sftp.exe").as_path())
    );
    // A directory alone is never a match: `is_file` keeps dirs out.
    fs::create_dir_all(first.join("ssh-keyscan")).unwrap();
    assert_eq!(resolve_in(&[first, second], "ssh-keyscan"), None);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn keyscan_matches_existing_pinned_algorithm_across_reordered_keys() {
    let _guard = env_lock();
    let dir = std::env::temp_dir().join(format!("hls-sftp-multikey-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    std::env::set_var("HLS_V7_DATA_DIR", &dir);
    let rsa_line = "nas.local ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQFixtureRsaKey";
    let ed_line = "nas.local ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFixtureEdKey";
    let rsa_fp = parse_keyscan_line(rsa_line).unwrap().1;
    // Pre-pin the RSA fingerprint (e.g. from native libssh2/russh session).
    tofu_record("nas.local", 22, &rsa_fp).unwrap();
    // ssh-keyscan returns ed25519 first and rsa second: must match pinned rsa key.
    std::env::set_var("HLS_V7_SFTP_KEYSCAN", format!("{ed_line}\n{rsa_line}\n"));
    let ssh_path = pin_remote_host("nas.local", 22).unwrap();
    let stored = fs::read_to_string(ssh_path).unwrap();
    assert!(
        stored.contains("ssh-rsa"),
        "expected pinned rsa line in {stored}"
    );
    // When neither returned key matches the pinned fingerprint, fail closed.
    std::env::set_var(
        "HLS_V7_SFTP_KEYSCAN",
        "nas.local ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMismatchedKey\n",
    );
    assert!(pin_remote_host("nas.local", 22).is_err());
    std::env::remove_var("HLS_V7_SFTP_KEYSCAN");
    std::env::remove_var("HLS_V7_DATA_DIR");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn openssh_fallback_batch_never_appends_without_verified_mtime() {
    assert!(openssh_batch_script("/pub/a.bin", "/tmp/a\nb").is_err());
    assert!(openssh_batch_script("/pub/\"a.bin", "/tmp/a").is_err());
    let script = openssh_batch_script("/pub/a.bin", "/tmp/a.bin").unwrap();
    assert!(script.contains("ls -l \"/pub/a.bin\""));
    assert!(script.contains("\nget \"/pub/a.bin\" \"/tmp/a.bin\"\n"));
    assert!(!script.contains("get -a"));
}

#[test]
fn exact_size_resume_returns_immediately_without_reopening_or_truncating() {
    struct PanicOnOpenSession {
        stat: SftpStat,
    }
    impl SftpSession for PanicOnOpenSession {
        fn stat(&self, _path: &str) -> Result<SftpStat, String> {
            Ok(self.stat.clone())
        }
        fn open(&self, _path: &str) -> Result<Box<dyn SftpFile>, String> {
            panic!("exact-size resume must not reopen or re-download remote file");
        }
    }

    let root = std::env::temp_dir().join(format!(
        "hls-sftp-exact-resume-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let target = parse_sftp_url("sftp://lee@nas.local/pub/exact.bin").unwrap();
    let output = root.join("payload.downloading");
    let payload = b"already-complete-payload";
    fs::write(&output, payload).unwrap();
    let stat = SftpStat {
        size: payload.len() as u64,
        mtime: "1700000000".into(),
    };
    assert_eq!(
        resume_offset(
            payload.len() as u64,
            &stat,
            &target.resource_key(),
            &ResumeState {
                version: STATE_VERSION,
                resource_key: target.resource_key(),
                total: stat.size,
                mtime: stat.mtime.clone(),
                offset: stat.size,
            },
        ),
        stat.size
    );
    save_state(
        &state_path(&output),
        &ResumeState {
            version: STATE_VERSION,
            resource_key: target.resource_key(),
            total: stat.size,
            mtime: stat.mtime.clone(),
            offset: stat.size,
        },
    )
    .unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let session = PanicOnOpenSession { stat };
    let got = download_with_session(&target, &output, &control, &session).unwrap();
    assert_eq!(got, payload.len() as u64);
    assert_eq!(fs::read(&output).unwrap(), payload);
    assert!(!state_path(&output).exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn periodic_and_read_error_checkpoints_persist_resume_state() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct InterruptingFile {
        data: Arc<Vec<u8>>,
        pos: usize,
        fail_at: Option<usize>,
        saw_periodic_checkpoint: Arc<AtomicBool>,
        state_file: PathBuf,
    }
    impl SftpFile for InterruptingFile {
        fn seek(&mut self, offset: u64) -> Result<(), String> {
            self.pos = offset as usize;
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
            if self.pos >= CHECKPOINT_BYTES as usize && self.state_file.exists() {
                self.saw_periodic_checkpoint.store(true, Ordering::SeqCst);
            }
            if let Some(limit) = self.fail_at {
                if self.pos >= limit {
                    return Err("simulated SFTP transport disconnect".into());
                }
                let remain = (limit - self.pos).min(buf.len());
                buf[..remain].copy_from_slice(&self.data[self.pos..self.pos + remain]);
                self.pos += remain;
                return Ok(remain);
            }
            let remain = (self.data.len() - self.pos).min(buf.len());
            buf[..remain].copy_from_slice(&self.data[self.pos..self.pos + remain]);
            self.pos += remain;
            Ok(remain)
        }
    }
    struct InterruptingSession {
        data: Arc<Vec<u8>>,
        fail_at: Option<usize>,
        saw_periodic_checkpoint: Arc<AtomicBool>,
        state_file: PathBuf,
    }
    impl SftpSession for InterruptingSession {
        fn stat(&self, _path: &str) -> Result<SftpStat, String> {
            Ok(SftpStat {
                size: self.data.len() as u64,
                mtime: "1700000123".into(),
            })
        }
        fn open(&self, _path: &str) -> Result<Box<dyn SftpFile>, String> {
            Ok(Box::new(InterruptingFile {
                data: Arc::clone(&self.data),
                pos: 0,
                fail_at: self.fail_at,
                saw_periodic_checkpoint: Arc::clone(&self.saw_periodic_checkpoint),
                state_file: self.state_file.clone(),
            }))
        }
    }

    let root = std::env::temp_dir().join(format!(
        "hls-sftp-err-ckpt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let total_len = (CHECKPOINT_BYTES as usize) + 256 * 1024;
    let fail_offset = (CHECKPOINT_BYTES as usize) + 128 * 1024;
    let payload = Arc::new((0..total_len).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let output = root.join("payload.downloading");
    let state_file = state_path(&output);
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let target = parse_sftp_url("sftp://lee@nas.local/pub/large.bin").unwrap();
    let saw_periodic = Arc::new(AtomicBool::new(false));

    let failing = InterruptingSession {
        data: Arc::clone(&payload),
        fail_at: Some(fail_offset),
        saw_periodic_checkpoint: Arc::clone(&saw_periodic),
        state_file: state_file.clone(),
    };
    let err = download_with_session(&target, &output, &control, &failing).unwrap_err();
    assert!(err.contains("disconnect"), "{err}");
    assert!(
        saw_periodic.load(Ordering::SeqCst),
        "expected periodic checkpoint at >= 4 MiB during transfer"
    );
    let saved = load_state(&state_file);
    assert_eq!(saved.offset, fail_offset as u64);
    assert_eq!(fs::metadata(&output).unwrap().len(), fail_offset as u64);

    // Second attempt resumes cleanly from `fail_offset` and finishes without corrupting bytes.
    let succeeding = InterruptingSession {
        data: Arc::clone(&payload),
        fail_at: None,
        saw_periodic_checkpoint: saw_periodic,
        state_file: state_file.clone(),
    };
    let done = download_with_session(&target, &output, &control, &succeeding).unwrap();
    assert_eq!(done, total_len as u64);
    assert_eq!(fs::read(&output).unwrap(), *payload);
    assert!(!state_file.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn parse_sftp_url_supports_case_insensitive_scheme_ipv6_and_strict_host_whitespace() {
    let v6_default = parse_sftp_url(" \u{feff}SFTP://alice@[::1]/pub/video.mp4 ").unwrap();
    assert_eq!(v6_default.host, "::1");
    assert_eq!(v6_default.port, 22);
    assert_eq!(v6_default.user, "alice");
    assert_eq!(v6_default.path, "/pub/video.mp4");
    assert_eq!(
        v6_default.resource_key(),
        "sftp://alice@[::1]:22/pub/video.mp4"
    );
    assert_eq!(openssh_destination(&v6_default.host), "[::1]");
    assert_eq!(tofu_host_key(&v6_default.host, v6_default.port), "[::1]:22");

    let v6_port =
        parse_sftp_url("Sftp://bob:s3cr%3At@[2001:0DB8:0:0::1]:2222/archive.tar").unwrap();
    assert_eq!(v6_port.host, "2001:db8::1");
    assert_eq!(v6_port.port, 2222);
    assert_eq!(v6_port.user, "bob");
    assert_eq!(v6_port.password, "s3cr:t");
    assert_eq!(
        v6_port.resource_key(),
        "sftp://bob@[2001:db8::1]:2222/archive.tar"
    );
    assert_eq!(
        tofu_host_key(&v6_port.host, v6_port.port),
        "[2001:db8::1]:2222"
    );

    for invalid in [
        "sftp://alice@::1/pub/a.bin",
        "sftp://alice@2001:db8::1:22/pub/a.bin",
        "sftp://alice@[::gggg]/pub/a.bin",
        "sftp://alice@[::1/pub/a.bin",
        "sftp://alice@[::1]:0/pub/a.bin",
        "sftp://alice@[::1]:99999/pub/a.bin",
        "sftp://alice@[::1] /pub/a.bin",
        "sftp://alice@ host/pub/a.bin",
        "sftp://alice@ho st/pub/a.bin",
        "sftp://alice@host :22/pub/a.bin",
        "sftp://alice@host\u{00a0}/pub/a.bin",
        "sftp://alice@host\t/pub/a.bin",
    ] {
        assert!(parse_sftp_url(invalid).is_err(), "must reject {invalid:?}");
    }

    // Downloads reject authority whitespace so it can never bypass `net_policy`.
    let root = std::env::temp_dir().join(format!(
        "hls-sftp-ws-guard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let err = download_sftp_routed(
        "sftp://alice:secret@host /file.bin",
        &root.join("out.bin"),
        &control,
        "",
    )
    .unwrap_err();
    assert!(err.contains("主机名"), "{err}");
    let _ = fs::remove_dir_all(root);
}
