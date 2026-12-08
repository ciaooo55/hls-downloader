use super::*;

struct RecordedOps {
    opened_targets: RefCell<Vec<String>>,
    revealed_files: RefCell<Vec<PathBuf>>,
    clipboard: RefCell<Vec<String>>,
    chromium_pages_opened: Cell<u32>,
    firefox_pages_opened: Cell<u32>,
}

impl RecordedOps {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            opened_targets: RefCell::new(Vec::new()),
            revealed_files: RefCell::new(Vec::new()),
            clipboard: RefCell::new(Vec::new()),
            chromium_pages_opened: Cell::new(0),
            firefox_pages_opened: Cell::new(0),
        })
    }

    fn hooks(
        self: &Rc<Self>,
        install_root: Option<PathBuf>,
        local_app_data: Option<PathBuf>,
        current_dir: Option<PathBuf>,
    ) -> SystemHooks {
        let opened = Rc::clone(self);
        let revealed = Rc::clone(self);
        let clip = Rc::clone(self);
        let chromium = Rc::clone(self);
        let firefox = Rc::clone(self);
        SystemHooks {
            install_root: Box::new(move || install_root.clone()),
            local_app_data: Box::new(move || local_app_data.clone()),
            current_dir: Box::new(move || current_dir.clone()),
            open_target: Box::new(move |target| {
                opened.opened_targets.borrow_mut().push(target.to_owned());
                Ok(())
            }),
            reveal_file: Box::new(move |path| {
                revealed
                    .revealed_files
                    .borrow_mut()
                    .push(path.to_path_buf());
                Ok(())
            }),
            copy_clipboard: Box::new(move |text| {
                clip.clipboard.borrow_mut().push(text.to_owned());
                Ok(())
            }),
            open_chromium_extensions: Box::new(move || {
                chromium
                    .chromium_pages_opened
                    .set(chromium.chromium_pages_opened.get() + 1);
                Some("edge://extensions")
            }),
            open_firefox_debugging: Box::new(move || {
                firefox
                    .firefox_pages_opened
                    .set(firefox.firefox_pages_opened.get() + 1);
                true
            }),
        }
    }
}

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(label: &str) -> Self {
        static NEXT_DIR: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "hls-system-tools-{label}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Builds a valid uncompressed (Store) ZIP archive with independent local and central names
/// so tests can verify both legitimate `tar.exe` unpacking and dual-header attack rejection.
fn build_test_zip(entries: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut central = Vec::new();
    for &(local_name, central_name, content) in entries {
        let local_offset = archive.len() as u32;
        let crc = crc32_ieee(content);
        let size = content.len() as u32;
        let local_bytes = local_name.as_bytes();
        archive.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        archive.extend_from_slice(&20u16.to_le_bytes()); // version needed
        archive.extend_from_slice(&0u16.to_le_bytes()); // flags
        archive.extend_from_slice(&0u16.to_le_bytes()); // method: Store
        archive.extend_from_slice(&0u16.to_le_bytes()); // mtime
        archive.extend_from_slice(&0u16.to_le_bytes()); // mdate
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&(local_bytes.len() as u16).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
        archive.extend_from_slice(local_bytes);
        archive.extend_from_slice(content);

        let central_bytes = central_name.as_bytes();
        central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by (DOS)
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method: Store
        central.extend_from_slice(&0u16.to_le_bytes()); // mtime
        central.extend_from_slice(&0u16.to_le_bytes()); // mdate
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(central_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(central_bytes);
    }
    let cd_offset = archive.len() as u32;
    let cd_size = central.len() as u32;
    archive.extend_from_slice(&central);
    archive.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive
}

fn chromium_manifest_json(version: &str) -> Vec<u8> {
    serde_json::json!({
        "manifest_version": 3,
        "name": "HLS Downloader",
        "version": version,
        "key": "test-chromium-public-key",
        "action": { "default_popup": "popup.html" }
    })
    .to_string()
    .into_bytes()
}

fn firefox_manifest_json(version: &str) -> Vec<u8> {
    serde_json::json!({
        "manifest_version": 3,
        "name": "HLS Downloader",
        "version": version,
        "action": { "default_popup": "popup.html" },
        "browser_specific_settings": {
            "gecko": { "id": "hls-downloader-store@ciaooo55.com" }
        }
    })
    .to_string()
    .into_bytes()
}

fn tools() -> Rc<SystemTools> {
    crate::offscreen::OffscreenPlatform::init_test();
    let next = Cell::new(0);
    SystemTools::new(
        WorkbenchWindow::new().unwrap(),
        Rc::new(|_| true),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
    )
    .unwrap()
}

fn handoffs(request_id: u64, status: &str) -> CorePipeResponse {
    CorePipeResponse::Handoffs {
        request_id,
        items: vec![serde_json::json!({"status": status, "presentation": "pending"}).to_string()],
        next: None,
    }
}

fn overlapping_handoffs(order: [u64; 2]) {
    let tools = tools();
    assert!(tools.window.borrow().is_none());
    assert!(tools.decision.borrow().is_none());
    tools.action("handoffs");
    tools.action("handoffs");
    assert_eq!(tools.handoff_request.get(), Some(2));
    assert!(tools.keeps_ui_alive());
    for id in order {
        tools.response(&handoffs(id, if id == 1 { "stale" } else { "current" }));
        assert!(!tools.pending.borrow().contains(&id));
        if id == 1 {
            assert!(!tools.handoffs.borrow().contains("stale"));
        }
    }
    assert!(tools.pending.borrow().is_empty());
    assert_eq!(tools.handoff_request.get(), None);
    assert_eq!(tools.handoffs.borrow().as_str(), "current · 等待确认");
    tools.show("browser");
    assert_eq!(
        tools
            .window
            .borrow()
            .as_ref()
            .unwrap()
            .get_content()
            .as_str(),
        "current · 等待确认"
    );
    tools.close();
    assert!(!tools.keeps_ui_alive());
}

#[test]
fn superseded_handoff_response_before_current_releases_pending_id() {
    overlapping_handoffs([1, 2]);
}

#[test]
fn superseded_handoff_response_after_current_cannot_overwrite_display() {
    overlapping_handoffs([2, 1]);
}

#[test]
fn handoff_error_and_resync_clear_active_request() {
    let tools = tools();
    tools.action("handoffs");
    tools.response(&CorePipeResponse::Error {
        request_id: Some(1),
        code: "failed".into(),
        message: "failed".into(),
    });
    assert_eq!(tools.handoff_request.get(), None);
    assert!(!tools.keeps_ui_alive());
    tools.action("handoffs");
    tools.resynchronize();
    assert_eq!(tools.handoff_request.get(), None);
    assert!(!tools.keeps_ui_alive());
}

#[test]
fn unrelated_error_while_hidden_does_not_become_footer_notice() {
    let tools = tools();
    tools.event(&EventEnvelope {
        sequence: 8,
        event: CoreEvent::Error {
            code: "task_action".into(),
            message: "第 1 项：libmpv-2.dll 无法加载".into(),
        },
    });
    assert!(tools.notice.borrow().is_empty());
    tools.event(&EventEnvelope {
        sequence: 9,
        event: CoreEvent::Error {
            code: "update_failed".into(),
            message: "GitHub releases HTTP 403".into(),
        },
    });
    assert_eq!(tools.notice.borrow().as_str(), "GitHub releases HTTP 403");
}

#[test]
fn power_action_pending_does_not_open_decision_window() {
    let tools = tools();
    tools.event(&EventEnvelope {
        sequence: 7,
        event: CoreEvent::PowerActionPending {
            action: "shutdown".into(),
            title: "全部任务已完成".into(),
            delay_seconds: 30,
        },
    });
    assert!(tools.decisions.borrow().is_empty());
    assert!(tools.decision.borrow().is_none());
    assert!(tools
        .notices
        .borrow()
        .back()
        .is_some_and(|n| n.contains("关机") && n.contains("30")));
}

#[test]
fn themed_confirm_runs_callback_only_on_accept_and_deduplicates_by_tag() {
    let tools = tools();
    let fired = Rc::new(Cell::new(0u32));
    for _ in 0..2 {
        let fired = Rc::clone(&fired);
        tools.confirm(
            "delete",
            "删除任务",
            "将处理 1 个任务。".into(),
            "删除任务",
            true,
            Box::new(move || fired.set(fired.get() + 1)),
        );
    }
    assert_eq!(tools.decisions.borrow().len(), 1);
    let decision = tools.decision.borrow().as_ref().unwrap().clone_strong();
    assert!(decision.window().is_visible());
    assert_eq!(decision.get_heading().as_str(), "删除任务");
    assert_eq!(decision.get_confirm_label().as_str(), "删除任务");
    assert!(decision.get_danger());

    // Cancelling drops the pending confirmation without firing the callback.
    decision.invoke_decided(false);
    assert_eq!(fired.get(), 0);
    assert!(!decision.window().is_visible());

    // Confirming invokes the callback exactly once and closes DecisionWindow.
    let fired_accept = Rc::clone(&fired);
    tools.confirm(
        "delete",
        "删除任务",
        "确认删除？".into(),
        "删除任务",
        true,
        Box::new(move || fired_accept.set(fired_accept.get() + 1)),
    );
    decision.invoke_decided(true);
    assert_eq!(fired.get(), 1);
    assert!(!decision.window().is_visible());
}

#[test]
fn install_update_uses_themed_decision_window() {
    crate::offscreen::OffscreenPlatform::init_test();
    let sent = Rc::new(RefCell::new(Vec::<CorePipeRequest>::new()));
    let sent_ref = Rc::clone(&sent);
    let next = Cell::new(0);
    let tools = SystemTools::new(
        WorkbenchWindow::new().unwrap(),
        Rc::new(move |req| {
            sent_ref.borrow_mut().push(req);
            true
        }),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
    )
    .unwrap();
    tools.set_can_install(true);
    tools.action("install_update");
    assert!(sent.borrow().is_empty());
    let decision = tools.decision.borrow().as_ref().unwrap().clone_strong();
    assert!(decision.window().is_visible());
    assert_eq!(decision.get_heading().as_str(), "安装更新");
    decision.invoke_decided(true);
    assert_eq!(sent.borrow().len(), 1);
    assert!(matches!(
        sent.borrow()[0],
        CorePipeRequest::Command {
            command: CoreCommand::InstallUpdate { .. },
            ..
        }
    ));
    assert!(tools.busy.get());
}

#[test]
fn packaged_chromium_zip_auto_unpacks_to_localappdata_and_guides_user() {
    crate::offscreen::OffscreenPlatform::init_test();
    let sandbox = TempTestDir::new("chromium-unpack");
    // Simulate MSI/Portable layout where presenter lives in `<root>/app/resources`
    // and extension archive ships at `<root>/app/resources/extensions/HLSDownloader-<ver>-Chromium.zip`.
    let presenter_dir = sandbox
        .path()
        .join("HLSDownloader")
        .join("app")
        .join("resources");
    let ext_dir = presenter_dir.join("extensions");
    let local_app_data = sandbox.path().join("LocalAppData");
    let empty_cwd = sandbox.path().join("empty-cwd");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::create_dir_all(&local_app_data).unwrap();
    std::fs::create_dir_all(&empty_cwd).unwrap();

    let version = env!("CARGO_PKG_VERSION");
    let manifest = chromium_manifest_json(version);
    let zip_bytes = build_test_zip(&[
        ("manifest.json", "manifest.json", &manifest),
        (
            "popup.html",
            "popup.html",
            b"<!doctype html><title>HLS</title>",
        ),
        ("chunks/bg.js", "chunks/bg.js", b"console.log('ready');"),
    ]);
    let zip_path = ext_dir.join(format!("HLSDownloader-{version}-Chromium.zip"));
    std::fs::write(&zip_path, zip_bytes).unwrap();

    let recorded = RecordedOps::new();
    let next = Cell::new(0);
    let tools = SystemTools::new_with_hooks(
        WorkbenchWindow::new().unwrap(),
        Rc::new(|_| true),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
        recorded.hooks(
            Some(presenter_dir),
            Some(local_app_data.clone()),
            Some(empty_cwd),
        ),
    )
    .unwrap();

    tools.show("browser");
    tools.action("chromium");

    let expected_unpacked = local_app_data
        .join("HLS Downloader")
        .join("extension-unpacked")
        .join(version)
        .join("Chromium");
    assert!(expected_unpacked.join("manifest.json").is_file());
    assert!(expected_unpacked.join("popup.html").is_file());
    assert!(expected_unpacked.join("chunks").join("bg.js").is_file());

    let expected_str = expected_unpacked.to_string_lossy().into_owned();
    assert_eq!(
        recorded.opened_targets.borrow().as_slice(),
        [expected_str.as_str()]
    );
    assert_eq!(
        recorded.clipboard.borrow().as_slice(),
        [expected_str.as_str()]
    );
    assert_eq!(recorded.chromium_pages_opened.get(), 1);
    assert_eq!(tools.notice_tone.borrow().as_str(), "success");
    assert!(
        tools.notice.borrow().contains(CHROMIUM_UNPACKED_GUIDE),
        "unexpected notice: {}",
        tools.notice.borrow()
    );
    assert!(tools.handoffs.borrow().contains(&expected_str));
    assert!(tools.handoffs.borrow().contains("开发者模式"));

    // Clicking a second time reuses the verified unpacked folder cleanly.
    tools.action("chromium");
    assert_eq!(recorded.chromium_pages_opened.get(), 2);
    assert_eq!(tools.notice_tone.borrow().as_str(), "success");
    tools.close();
}

#[test]
fn extension_zip_validator_rejects_traversal_backslashes_mismatch_and_bad_manifest() {
    let valid_manifest = chromium_manifest_json(env!("CARGO_PKG_VERSION"));

    // 1. Parent traversal (`..`) rejected before extraction.
    let traversal = build_test_zip(&[
        ("manifest.json", "manifest.json", &valid_manifest),
        ("../evil.dll", "../evil.dll", b"bad"),
    ]);
    assert!(validate_extension_zip_entries(&traversal).is_err());

    // 2. Backslash entry path rejected.
    let backslash = build_test_zip(&[
        ("manifest.json", "manifest.json", &valid_manifest),
        ("chunks\\bg.js", "chunks\\bg.js", b"bad"),
    ]);
    assert!(validate_extension_zip_entries(&backslash).is_err());

    // 3. Drive letter / reserved device name rejected.
    let reserved = build_test_zip(&[
        ("manifest.json", "manifest.json", &valid_manifest),
        ("NUL.txt", "NUL.txt", b"bad"),
    ]);
    assert!(validate_extension_zip_entries(&reserved).is_err());

    // 4. Dual-header spoofing (Central Directory says safe, Local Header says `../evil.dll`) rejected.
    let spoofed = build_test_zip(&[
        ("manifest.json", "manifest.json", &valid_manifest),
        ("../evil.dll", "safe.js", b"bad"),
    ]);
    assert!(validate_extension_zip_entries(&spoofed).is_err());

    // 5. Missing root `manifest.json` rejected.
    let no_manifest = build_test_zip(&[("popup.html", "popup.html", b"hi")]);
    assert!(validate_extension_zip_entries(&no_manifest).is_err());

    // 6. Wrong manifest version fails post-unpack validation and cleans up staging.
    let sandbox = TempTestDir::new("bad-version");
    let ext_dir = sandbox.path().join("extensions");
    let local_app_data = sandbox.path().join("LocalAppData");
    std::fs::create_dir_all(&ext_dir).unwrap();
    let wrong_manifest = chromium_manifest_json("0.0.1");
    let wrong_zip = build_test_zip(&[
        ("manifest.json", "manifest.json", &wrong_manifest),
        ("popup.html", "popup.html", b"hi"),
    ]);
    std::fs::write(ext_dir.join("Chromium.zip"), wrong_zip).unwrap();
    let err = resolve_chromium_extension(
        Some(sandbox.path()),
        Some(&local_app_data),
        None,
        env!("CARGO_PKG_VERSION"),
    )
    .unwrap_err();
    assert!(err.contains("manifest.json"));
}

#[test]
fn firefox_action_reveals_bundled_zip_and_opens_debugging_without_amo_url() {
    crate::offscreen::OffscreenPlatform::init_test();
    let sandbox = TempTestDir::new("firefox-zip");
    // Simulate Portable top-level `<portable>/extensions/HLSDownloader-<ver>-Firefox.zip`
    // reached from presenter in `<portable>/app/resources`.
    let portable_root = sandbox.path().join("HLSDownloader");
    let presenter_dir = portable_root.join("app").join("resources");
    let ext_dir = portable_root.join("extensions");
    let empty_cwd = sandbox.path().join("empty-cwd");
    std::fs::create_dir_all(&presenter_dir).unwrap();
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::create_dir_all(&empty_cwd).unwrap();

    let version = env!("CARGO_PKG_VERSION");
    let ff_manifest = firefox_manifest_json(version);
    let zip_bytes = build_test_zip(&[
        ("manifest.json", "manifest.json", &ff_manifest),
        ("popup.html", "popup.html", b"<!doctype html>"),
    ]);
    let ff_zip = ext_dir.join(format!("HLSDownloader-{version}-Firefox.zip"));
    std::fs::write(&ff_zip, zip_bytes).unwrap();

    let recorded = RecordedOps::new();
    let next = Cell::new(0);
    let tools = SystemTools::new_with_hooks(
        WorkbenchWindow::new().unwrap(),
        Rc::new(|_| true),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
        recorded.hooks(Some(presenter_dir), None, Some(empty_cwd)),
    )
    .unwrap();

    tools.action("firefox");

    assert!(
        recorded
            .opened_targets
            .borrow()
            .iter()
            .all(|url| !url.contains("addons.mozilla.org")),
        "must never open unshipped AMO store URL"
    );
    assert_eq!(
        recorded.revealed_files.borrow().as_slice(),
        std::slice::from_ref(&ff_zip)
    );
    assert_eq!(recorded.firefox_pages_opened.get(), 1);
    assert_eq!(tools.notice_tone.borrow().as_str(), "success");
    assert!(tools.notice.borrow().contains(FIREFOX_DEBUGGING_URL));
    assert!(tools.handoffs.borrow().contains("Mozilla 签名"));
}

#[test]
fn unsigned_build_disables_in_app_download_and_opens_github_release_page() {
    crate::offscreen::OffscreenPlatform::init_test();
    let recorded = RecordedOps::new();
    let sent = Rc::new(RefCell::new(Vec::<CorePipeRequest>::new()));
    let sent_ref = Rc::clone(&sent);
    let next = Cell::new(0);
    let tools = SystemTools::new_with_hooks(
        WorkbenchWindow::new().unwrap(),
        Rc::new(move |req| {
            sent_ref.borrow_mut().push(req);
            true
        }),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
        recorded.hooks(None, None, None),
    )
    .unwrap();
    tools.signing_configured.set(false);

    let release_url = "https://github.com/ciaooo55/hls-downloader/releases/tag/v10.2.0";
    tools.event(&EventEnvelope {
        sequence: 11,
        event: CoreEvent::UpdateAvailable {
            current: "10.1.0".into(),
            latest: "10.2.0".into(),
            notes: "Bug fixes".into(),
            release_url: release_url.into(),
            installer_name: "HLSDownloader-10.2.0-Windows-x64.msi".into(),
            installer_size: 154_453_055,
            sha256_verified: true,
        },
    });

    assert!(!tools.can_download.get());
    assert!(!tools.can_install.get());
    assert!(tools.can_open_release.get());
    let window = tools.window.borrow().as_ref().unwrap().clone_strong();
    assert!(!window.get_can_download());
    assert!(window.get_can_open_release());
    assert!(tools.update.borrow().contains("未嵌入代码签名证书"));
    assert!(tools.update.borrow().contains(release_url));

    // Attempting `download_update` on an unsigned build must never dispatch `DownloadUpdate`.
    tools.action("download_update");
    assert!(sent.borrow().is_empty());

    // Clicking `open_release` opens the retained GitHub Release page in the user's browser.
    tools.action("open_release");
    assert_eq!(recorded.opened_targets.borrow().as_slice(), [release_url]);
    assert_eq!(tools.notice_tone.borrow().as_str(), "success");
    tools.close();
}

#[test]
fn release_url_validation_accepts_only_https_github_urls() {
    assert_eq!(
        sanitize_github_release_url(
            "https://github.com/ciaooo55/hls-downloader/releases/tag/v10.2.0"
        )
        .as_deref(),
        Some("https://github.com/ciaooo55/hls-downloader/releases/tag/v10.2.0")
    );
    assert_eq!(
        sanitize_github_release_url(
            "  HTTPS://GitHub.com/ciaooo55/hls-downloader/releases/latest  "
        )
        .as_deref(),
        Some("https://github.com/ciaooo55/hls-downloader/releases/latest")
    );
    for rejected in [
        "",
        "http://github.com/ciaooo55/hls-downloader/releases/latest",
        "https://github.com/",
        "https://github.com.evil.test/ciaooo55/hls-downloader",
        "https://github.com@evil.test/ciaooo55/hls-downloader",
        "https://github.com:8443/ciaooo55/hls-downloader/releases",
        "https://github.com/ciaooo55/../evil/releases",
        "https://github.com/ciaooo55/%2e%2e/evil",
        "https://evil.example/HLSDownloader.exe",
        "file:///C:/Windows/System32/calc.exe",
    ] {
        assert_eq!(
            sanitize_github_release_url(rejected),
            None,
            "expected {rejected} to be rejected"
        );
    }
    assert!(is_valid_signing_thumbprint(Some(
        "00112233445566778899aabbccddeeff00112233"
    )));
    assert!(!is_valid_signing_thumbprint(None));
    assert!(!is_valid_signing_thumbprint(Some("")));
    assert!(!is_valid_signing_thumbprint(Some("not-hex")));
}

#[test]
fn signed_build_preserves_download_install_flow_and_recovers_on_winverifytrust_error() {
    crate::offscreen::OffscreenPlatform::init_test();
    let recorded = RecordedOps::new();
    let sent = Rc::new(RefCell::new(Vec::<CorePipeRequest>::new()));
    let sent_ref = Rc::clone(&sent);
    let next = Cell::new(0);
    let tools = SystemTools::new_with_hooks(
        WorkbenchWindow::new().unwrap(),
        Rc::new(move |req| {
            sent_ref.borrow_mut().push(req);
            true
        }),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
        recorded.hooks(None, None, None),
    )
    .unwrap();
    tools.signing_configured.set(true);

    let release_url = "https://github.com/ciaooo55/hls-downloader/releases/tag/v10.2.0";
    tools.event(&EventEnvelope {
        sequence: 30,
        event: CoreEvent::UpdateAvailable {
            current: "10.1.0".into(),
            latest: "10.2.0".into(),
            notes: "Signed release".into(),
            release_url: release_url.into(),
            installer_name: "HLSDownloader-10.2.0-Windows-x64.msi".into(),
            installer_size: 120_000_000,
            sha256_verified: true,
        },
    });
    assert!(tools.can_download.get());
    assert!(tools.can_open_release.get());

    // Signed build dispatches `DownloadUpdate`.
    tools.action("download_update");
    assert_eq!(sent.borrow().len(), 1);
    let req_id = match &sent.borrow()[0] {
        CorePipeRequest::Command {
            request_id,
            command: CoreCommand::DownloadUpdate,
        } => *request_id,
        other => panic!("expected DownloadUpdate, got {other:?}"),
    };

    // Simulate `WinVerifyTrust 0x800B0100` failure on the downloaded installer.
    tools.response(&CorePipeResponse::Error {
        request_id: Some(req_id),
        code: "update_failed".into(),
        message: "升级安装包 Authenticode 信任校验失败（WinVerifyTrust 0x800B0100）".into(),
    });
    assert!(!tools.busy.get());
    assert!(!tools.can_download.get());
    assert!(!tools.can_install.get());
    assert!(tools.can_open_release.get());
    assert!(tools.update.borrow().contains("自动升级未完成"));
    assert!(tools.update.borrow().contains(release_url));

    // User can immediately open the retained GitHub Release page to upgrade manually.
    tools.action("open_release");
    assert_eq!(recorded.opened_targets.borrow().as_slice(), [release_url]);

    // Also verify normal `UpdateReady` -> `can_install` flow still works when verification passes.
    tools.event(&EventEnvelope {
        sequence: 31,
        event: CoreEvent::UpdateReady {
            latest: "10.2.0".into(),
            installer_path: r"C:\Temp\HLSDownloader-10.2.0-Windows-x64.msi".into(),
            sha256: "a".repeat(64),
            product_name: "HLS Downloader".into(),
            product_version: "10.2.0".into(),
            upgrade_code: "{1C80D5F7-A1EC-4BAE-A4A6-E010C5A3EE6B}".into(),
        },
    });
    assert!(tools.can_install.get());
    assert!(!tools.can_download.get());
    tools.close();
}

#[test]
fn legal_docs_renders_terms_and_privacy_inline_without_tripping_file_dialogs_open_guard() {
    crate::offscreen::OffscreenPlatform::init_test();
    let sandbox = TempTestDir::new("legal-docs-live-open");
    let app_root = sandbox.path().join("HLSDownloader");
    let presenter_dir = app_root.join("app").join("resources");
    std::fs::create_dir_all(&presenter_dir).unwrap();
    std::fs::write(app_root.join("TERMS.md"), "# 随包用户协议测试正文\n条款一").unwrap();
    std::fs::write(
        app_root.join("PRIVACY.md"),
        "# 随包隐私政策测试正文\n隐私一",
    )
    .unwrap();

    let next = Cell::new(0);
    let hooks = SystemHooks {
        install_root: Box::new(move || Some(presenter_dir.clone())),
        local_app_data: Box::new(|| None),
        current_dir: Box::new(|| None),
        // Wire the REAL production `file_dialogs::open` guard (which rejects plain files)!
        open_target: Box::new(file_dialogs::open),
        reveal_file: Box::new(|_| Ok(())),
        copy_clipboard: Box::new(|_| Ok(())),
        open_chromium_extensions: Box::new(|| None),
        open_firefox_debugging: Box::new(|| false),
    };
    let tools = SystemTools::new_with_hooks(
        WorkbenchWindow::new().unwrap(),
        Rc::new(|_| true),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
        hooks,
    )
    .unwrap();

    tools.show("about");
    let window = tools.window.borrow().as_ref().unwrap().clone_strong();
    assert!(window
        .get_content()
        .contains(hls_client::LEGAL_TERMS_VERSION));

    // Clicking `legal_docs` renders both TERMS.md and PRIVACY.md inline with zero error!
    tools.action("legal_docs");
    assert_eq!(tools.notice_tone.borrow().as_str(), "success");
    let legal_content = window.get_content().to_string();
    assert!(legal_content.contains("随包用户协议测试正文"));
    assert!(legal_content.contains("随包隐私政策测试正文"));

    // Clicking `legal_docs` again returns to the About overview cleanly.
    tools.action("legal_docs");
    assert_eq!(tools.notice_tone.borrow().as_str(), "info");
    assert!(window.get_content().contains("配置与任务目录"));
    assert!(!window.get_content().contains("随包用户协议测试正文"));

    // Embedded fallback works even when no TERMS.md / PRIVACY.md exist on disk.
    let fallback_text = load_legal_and_privacy_text(None, None);
    assert!(fallback_text.contains("HLS Downloader 用户协议与免责声明"));
    assert!(fallback_text.contains("HLS Downloader 隐私政策"));
    tools.close();
}

#[test]
fn chromium_browser_candidate_order_exhausts_preferred_browser_across_all_roots_first_and_stamp_commits_last(
) {
    let sandbox = TempTestDir::new("browser-order-and-stamp");
    let pf64 = sandbox.path().join("ProgramFiles");
    let pfx86 = sandbox.path().join("ProgramFilesX86");
    let local = sandbox.path().join("LocalAppData");

    // Simulate 64-bit Windows where x86 Edge exists in Program Files (x86)
    // while Chrome is installed in 64-bit Program Files or LocalAppData!
    let x86_edge = pfx86.join("Microsoft/Edge/Application/msedge.exe");
    let local_chrome = local.join("Google/Chrome/Application/chrome.exe");
    std::fs::create_dir_all(x86_edge.parent().unwrap()).unwrap();
    std::fs::create_dir_all(local_chrome.parent().unwrap()).unwrap();
    std::fs::write(&x86_edge, b"edge").unwrap();
    std::fs::write(&local_chrome, b"chrome").unwrap();

    let roots = vec![pf64, pfx86, local];
    let chrome_preferred = ordered_chromium_extension_candidates(&roots, true);
    let first_existing_when_chrome_preferred = chrome_preferred
        .iter()
        .find(|(path, _)| path.is_file())
        .unwrap();
    assert_eq!(
        first_existing_when_chrome_preferred.1,
        "chrome://extensions"
    );

    let edge_preferred = ordered_chromium_extension_candidates(&roots, false);
    let first_existing_when_edge_preferred = edge_preferred
        .iter()
        .find(|(path, _)| path.is_file())
        .unwrap();
    assert_eq!(first_existing_when_edge_preferred.1, "edge://extensions");

    // Verify `.archive-stamp` is removed before publish and written ONLY if post-publish validation passes.
    let version = env!("CARGO_PKG_VERSION");
    let manifest = chromium_manifest_json(version);
    let zip_bytes = build_test_zip(&[
        ("manifest.json", "manifest.json", &manifest),
        ("popup.html", "popup.html", b"<!doctype html>"),
    ]);
    let zip_path = sandbox.path().join("Chromium.zip");
    std::fs::write(&zip_path, &zip_bytes).unwrap();
    let dest_dir = sandbox.path().join("unpacked").join("Chromium");
    unpack_chromium_extension_archive(&zip_path, &dest_dir, version).unwrap();
    assert!(dest_dir.join(".archive-stamp").is_file());

    // Hold an exclusive (`share_mode(0)`) handle on `popup.html` inside `dest_dir` so neither
    // `remove_dir_all(dest_dir)` nor `copy_directory_contents` can replace `popup.html`;
    // stale `.archive-stamp` MUST be removed before publish and never recreated on failure!
    std::fs::write(dest_dir.join(".archive-stamp"), "stale-stamp").unwrap();
    #[cfg(windows)]
    let _exclusive_lock = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(dest_dir.join("popup.html"))
            .unwrap()
    };
    let err = unpack_chromium_extension_archive(&zip_path, &dest_dir, version);
    assert!(err.is_err());
    assert!(
        !dest_dir.join(".archive-stamp").exists(),
        ".archive-stamp must not remain after a failed fallback publish"
    );
    #[cfg(windows)]
    drop(_exclusive_lock);
}

struct CustomZipEntry<'a> {
    local_name: &'a str,
    central_name: &'a str,
    content: &'a [u8],
    version_made_by: u16,
    local_flags: u16,
    central_flags: u16,
    external_attrs: u32,
    disk_start: u16,
}

impl<'a> CustomZipEntry<'a> {
    fn plain(name: &'a str, content: &'a [u8]) -> Self {
        Self {
            local_name: name,
            central_name: name,
            content,
            version_made_by: 20,
            local_flags: 0,
            central_flags: 0,
            external_attrs: 0,
            disk_start: 0,
        }
    }
}

fn build_custom_test_zip(
    entries: &[CustomZipEntry<'_>],
    eocd_entries_on_disk_override: Option<u16>,
) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        let local_offset = archive.len() as u32;
        let crc = crc32_ieee(entry.content);
        let size = entry.content.len() as u32;
        let local_bytes = entry.local_name.as_bytes();
        archive.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        archive.extend_from_slice(&20u16.to_le_bytes());
        archive.extend_from_slice(&entry.local_flags.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&(local_bytes.len() as u16).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(local_bytes);
        archive.extend_from_slice(entry.content);

        let central_bytes = entry.central_name.as_bytes();
        central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        central.extend_from_slice(&entry.version_made_by.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&entry.central_flags.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(central_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&entry.disk_start.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&entry.external_attrs.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(central_bytes);
    }
    let cd_offset = archive.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    let entries_on_disk = eocd_entries_on_disk_override.unwrap_or(count);
    archive.extend_from_slice(&central);
    archive.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&entries_on_disk.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive
}

fn create_test_dir_link(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "mklink", "/J"]).arg(link).arg(target);
        configure_hidden_command(&mut cmd);
        cmd.output().is_ok_and(|out| out.status.success())
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn remove_test_dir_link(link: &Path) {
    #[cfg(windows)]
    {
        let _ = std::fs::remove_dir(link);
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(link);
    }
}

#[test]
fn extension_zip_validator_rejects_darwin_symlinks_vfat_reparse_eocd_mismatch_and_lfh_encryption() {
    let valid_manifest = chromium_manifest_json(env!("CARGO_PKG_VERSION"));

    // 1. macOS/Darwin (`creator_os = 19`) POSIX symlink rejected.
    let mut darwin_link = CustomZipEntry::plain("link.js", b"../target");
    darwin_link.version_made_by = (19 << 8) | 20;
    darwin_link.external_attrs = 0o120_777u32 << 16;
    let zip = build_custom_test_zip(
        &[
            CustomZipEntry::plain("manifest.json", &valid_manifest),
            darwin_link,
        ],
        None,
    );
    let err = validate_extension_zip_entries(&zip).unwrap_err();
    assert!(err.contains("符号链接"), "err={err}");

    // 2. Non-UNIX creator_os (`0`) carrying POSIX S_IFLNK mode bits also rejected unconditionally.
    let mut dos_posix_link = CustomZipEntry::plain("link2.js", b"../target");
    dos_posix_link.version_made_by = 20;
    dos_posix_link.external_attrs = 0o120_777u32 << 16;
    let zip = build_custom_test_zip(
        &[
            CustomZipEntry::plain("manifest.json", &valid_manifest),
            dos_posix_link,
        ],
        None,
    );
    assert!(validate_extension_zip_entries(&zip).is_err());

    // 3. VFAT (`creator_os = 14`) reparse point bit (`0x0400`) rejected.
    let mut vfat_reparse = CustomZipEntry::plain("reparse.js", b"x");
    vfat_reparse.version_made_by = (14 << 8) | 20;
    vfat_reparse.external_attrs = 0x0400;
    let zip = build_custom_test_zip(
        &[
            CustomZipEntry::plain("manifest.json", &valid_manifest),
            vfat_reparse,
        ],
        None,
    );
    let err = validate_extension_zip_entries(&zip).unwrap_err();
    assert!(err.contains("重解析点"), "err={err}");

    // 4. EOCD `entries_on_disk != total_entries` rejected.
    let eocd_mismatch = build_custom_test_zip(
        &[
            CustomZipEntry::plain("manifest.json", &valid_manifest),
            CustomZipEntry::plain("popup.html", b"<!doctype html>"),
        ],
        Some(1),
    );
    assert!(validate_extension_zip_entries(&eocd_mismatch).is_err());

    // 5. LFH encrypted bit (`flags & 0x0001 != 0`) while CD flags == 0 rejected.
    let mut lfh_encrypted = CustomZipEntry::plain("popup.html", b"secret");
    lfh_encrypted.local_flags = 0x0001;
    lfh_encrypted.central_flags = 0;
    let zip = build_custom_test_zip(
        &[
            CustomZipEntry::plain("manifest.json", &valid_manifest),
            lfh_encrypted,
        ],
        None,
    );
    let err = validate_extension_zip_entries(&zip).unwrap_err();
    assert!(err.contains("加密"), "err={err}");

    // 6. Legitimate Darwin regular file and VFAT regular file are accepted.
    let mut darwin_regular = CustomZipEntry::plain("popup.html", b"<!doctype html>");
    darwin_regular.version_made_by = (19 << 8) | 20;
    darwin_regular.external_attrs = 0o100_644u32 << 16;
    let mut vfat_regular = CustomZipEntry::plain("chunks/bg.js", b"console.log(1);");
    vfat_regular.version_made_by = (14 << 8) | 20;
    vfat_regular.external_attrs = 0x0020; // FILE_ATTRIBUTE_ARCHIVE
    let ok_zip = build_custom_test_zip(
        &[
            CustomZipEntry::plain("manifest.json", &valid_manifest),
            darwin_regular,
            vfat_regular,
        ],
        None,
    );
    assert!(validate_extension_zip_entries(&ok_zip).is_ok());
}

#[test]
fn extract_zip_archive_fallback_clears_partial_tar_leftovers_and_rejects_reparse_dest() {
    let sandbox = TempTestDir::new("zip-fallback-cleanup");
    let version = env!("CARGO_PKG_VERSION");
    let manifest = chromium_manifest_json(version);
    let zip_bytes = build_test_zip(&[
        ("manifest.json", "manifest.json", &manifest),
        ("popup.html", "popup.html", b"<!doctype html><h1>ok</h1>"),
        ("chunks/bg.js", "chunks/bg.js", b"console.log('clean');"),
    ]);
    let zip_path = sandbox.path().join("Chromium.zip");
    std::fs::write(&zip_path, &zip_bytes).unwrap();

    // Simulate `tar.exe` failing after writing a conflicting `manifest.json` and extra partial file.
    let dest_dir = sandbox.path().join("staging");
    std::fs::create_dir_all(&dest_dir).unwrap();

    #[cfg(windows)]
    let powershell = system_root_dir()
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");

    extract_zip_archive_with(
        &zip_path,
        &dest_dir,
        |_, dest| {
            std::fs::write(dest.join("manifest.json"), b"partial-corrupt").unwrap();
            std::fs::write(dest.join("tar-partial.tmp"), b"leftover").unwrap();
            false
        },
        #[cfg(windows)]
        powershell.as_path(),
    )
    .expect("fallback extraction should clear partial leftovers and succeed");

    assert!(
        !dest_dir.join("tar-partial.tmp").exists(),
        "stale partial file left by failed tar must be cleared before fallback"
    );
    assert_eq!(
        std::fs::read(dest_dir.join("manifest.json")).unwrap(),
        manifest
    );
    assert_eq!(
        std::fs::read(dest_dir.join("popup.html")).unwrap(),
        b"<!doctype html><h1>ok</h1>"
    );
    assert_eq!(
        std::fs::read(dest_dir.join("chunks/bg.js")).unwrap(),
        b"console.log('clean');"
    );

    // `reset_extraction_staging_dir` must refuse to follow/delete a symlink or NTFS junction.
    let victim = sandbox.path().join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("keep.txt"), b"safe").unwrap();
    let link_dest = sandbox.path().join("staging-link");
    if create_test_dir_link(&link_dest, &victim) {
        let err = reset_extraction_staging_dir(&link_dest).unwrap_err();
        assert!(err.contains("类型异常"), "err={err}");
        assert!(
            victim.join("keep.txt").is_file(),
            "victim directory must remain untouched"
        );
        remove_test_dir_link(&link_dest);
    }
}

#[test]
fn publish_extracted_directory_fallback_prunes_stale_files_verifies_tree_and_rejects_link_dest() {
    let sandbox = TempTestDir::new("publish-fallback-prune");
    let version = env!("CARGO_PKG_VERSION");
    let manifest = chromium_manifest_json(version);
    let zip_bytes = build_test_zip(&[
        ("manifest.json", "manifest.json", &manifest),
        ("popup.html", "popup.html", b"<!doctype html>new"),
        ("chunks/bg.js", "chunks/bg.js", b"console.log('v2');"),
    ]);
    let zip_path = sandbox.path().join("Chromium.zip");
    std::fs::write(&zip_path, &zip_bytes).unwrap();

    let dest_dir = sandbox.path().join("unpacked").join("Chromium");
    std::fs::create_dir_all(dest_dir.join("chunks")).unwrap();
    std::fs::create_dir_all(dest_dir.join("legacy_dir")).unwrap();
    std::fs::write(dest_dir.join("manifest.json"), b"old-manifest").unwrap();
    std::fs::write(dest_dir.join("obsolete.js"), b"stale-root").unwrap();
    std::fs::write(dest_dir.join("chunks/old-chunk.js"), b"stale-chunk").unwrap();
    std::fs::write(dest_dir.join("legacy_dir/old.txt"), b"stale-dir").unwrap();

    // On Windows, open `dest_dir` with backup semantics and WITHOUT `FILE_SHARE_DELETE`
    // (same lock Explorer holds when viewing the folder), forcing `publish_extracted_directory`
    // into the fallback overlay-copy path while allowing files inside to be updated & pruned.
    #[cfg(windows)]
    let _dir_handle = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&dest_dir)
            .unwrap()
    };

    #[cfg(windows)]
    {
        unpack_chromium_extension_archive(&zip_path, &dest_dir, version).expect(
            "fallback publish should prune stale entries and pass post-publish verification",
        );
    }
    #[cfg(not(windows))]
    {
        let staging = sandbox.path().join("staging-direct");
        std::fs::create_dir_all(staging.join("chunks")).unwrap();
        std::fs::write(staging.join("manifest.json"), &manifest).unwrap();
        std::fs::write(staging.join("popup.html"), b"<!doctype html>new").unwrap();
        std::fs::write(staging.join("chunks/bg.js"), b"console.log('v2');").unwrap();
        sync_directory_contents(&staging, &dest_dir).unwrap();
        verify_extracted_tree(&dest_dir).unwrap();
    }

    assert!(
        !dest_dir.join("obsolete.js").exists(),
        "stale root file must be pruned"
    );
    assert!(
        !dest_dir.join("chunks/old-chunk.js").exists(),
        "stale nested file must be pruned"
    );
    assert!(
        !dest_dir.join("legacy_dir").exists(),
        "stale directory must be pruned"
    );
    assert_eq!(
        std::fs::read(dest_dir.join("popup.html")).unwrap(),
        b"<!doctype html>new"
    );
    assert_eq!(
        std::fs::read(dest_dir.join("chunks/bg.js")).unwrap(),
        b"console.log('v2');"
    );
    assert!(verify_extracted_tree(&dest_dir).is_ok());

    #[cfg(windows)]
    {
        assert!(dest_dir.join(".archive-stamp").is_file());
        drop(_dir_handle);
    }

    // Symlink / NTFS junction `dest_dir` MUST be rejected before touching target contents.
    let victim = sandbox.path().join("victim-publish");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("important.txt"), b"keep-me").unwrap();
    let link_dest = sandbox.path().join("dest-link");
    if create_test_dir_link(&link_dest, &victim) {
        let err = unpack_chromium_extension_archive(&zip_path, &link_dest, version).unwrap_err();
        assert!(err.contains("不是安全的普通目录"), "err={err}");
        assert!(
            victim.join("important.txt").is_file(),
            "target behind junction/symlink must never be modified or deleted"
        );
        assert!(!victim.join("manifest.json").exists());
        remove_test_dir_link(&link_dest);
    }
}

#[test]
fn update_available_falls_back_to_default_github_releases_when_release_url_is_missing() {
    crate::offscreen::OffscreenPlatform::init_test();
    let recorded = RecordedOps::new();
    let next = Cell::new(0);
    let tools = SystemTools::new_with_hooks(
        WorkbenchWindow::new().unwrap(),
        Rc::new(|_| true),
        Rc::new(move || {
            next.set(next.get() + 1);
            next.get()
        }),
        recorded.hooks(None, None, None),
    )
    .unwrap();

    // 1. Unsigned build + empty `release_url`: button must still be shown and open default URL.
    tools.signing_configured.set(false);
    tools.event(&EventEnvelope {
        sequence: 50,
        event: CoreEvent::UpdateAvailable {
            current: "10.1.0".into(),
            latest: "10.2.0".into(),
            notes: "Unsigned release notes".into(),
            release_url: String::new(),
            installer_name: "HLSDownloader-10.2.0-Windows-x64.msi".into(),
            installer_size: 120_000_000,
            sha256_verified: true,
        },
    });
    assert!(!tools.can_download.get());
    assert!(tools.can_open_release.get());
    let window = tools.window.borrow().as_ref().unwrap().clone_strong();
    assert!(window.get_can_open_release());
    assert!(tools.update.borrow().contains(DEFAULT_GITHUB_RELEASES_URL));
    assert!(tools.update.borrow().contains("打开发布页"));
    tools.action("open_release");
    assert_eq!(
        recorded.opened_targets.borrow().as_slice(),
        [DEFAULT_GITHUB_RELEASES_URL]
    );

    // 2. Signed build + missing/unverified MSI asset + invalid non-GitHub `release_url`:
    //    also falls back to `DEFAULT_GITHUB_RELEASES_URL` so button matches guidance text.
    recorded.opened_targets.borrow_mut().clear();
    tools.signing_configured.set(true);
    tools.event(&EventEnvelope {
        sequence: 51,
        event: CoreEvent::UpdateAvailable {
            current: "10.1.0".into(),
            latest: "10.2.1".into(),
            notes: "Portable only".into(),
            release_url: "https://evil.example/not-github".into(),
            installer_name: "HLSDownloader-10.2.1-Portable.zip".into(),
            installer_size: 90_000_000,
            sha256_verified: false,
        },
    });
    assert!(!tools.can_download.get());
    assert!(tools.can_open_release.get());
    assert!(window.get_can_open_release());
    assert!(tools.update.borrow().contains(DEFAULT_GITHUB_RELEASES_URL));
    tools.action("open_release");
    assert_eq!(
        recorded.opened_targets.borrow().as_slice(),
        [DEFAULT_GITHUB_RELEASES_URL]
    );
    tools.close();
}
