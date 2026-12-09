use super::*;

#[test]
fn installer_product_contract_matches_official_wix() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/build/build-native-v7-installer.ps1");
    if !script.is_file() {
        return;
    }
    let script = std::fs::read_to_string(script).unwrap();
    let wix = script
        .lines()
        .find(|line| line.contains("<Product "))
        .unwrap();
    assert!(wix.contains(&format!("Name=\"{EXPECTED_PRODUCT_NAME}\"")));
    assert!(wix.to_ascii_uppercase().contains(&format!(
        "UPGRADECODE=\"{}\"",
        normalize_guid(EXPECTED_UPGRADE_CODE)
    )));
    assert!(script.contains("InstallScope=\"perUser\""));
}

#[test]
fn installer_rejects_legacy_and_unrelated_product_names() {
    for name in ["HLSDownloader", "Unrelated Downloader"] {
        let identity = InstallerIdentity {
            product_name: name.into(),
            product_version: "10.0.0".into(),
            upgrade_code: EXPECTED_UPGRADE_CODE.into(),
            per_user: true,
        };
        assert!(validate_installer_identity_fields(&identity, "10.0.0")
            .unwrap_err()
            .contains("产品名"));
    }
}

#[cfg(windows)]
#[test]
fn installer_command_uses_system_directory_and_preserves_unicode_arguments() {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut directory = vec![0u16; 32768];
    let length = unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) };
    assert!(length > 0 && (length as usize) < directory.len());
    let expected =
        PathBuf::from(OsString::from_wide(&directory[..length as usize])).join("msiexec.exe");
    let args = msiexec_args(
        Path::new(r"C:\测试 更新\setup.msi"),
        Path::new(r"C:\测试 更新\install.log"),
    );
    let command = msiexec_command(&args).unwrap();
    assert_eq!(command.get_program(), expected.as_os_str());
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        args.iter().map(OsString::as_os_str).collect::<Vec<_>>()
    );
}

#[test]
fn verifier_rejection_is_recorded_before_msi_execution() {
    for error in ["rejected signer", "missing primary thumbprint"] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/audit-tests")
            .join(format!(
                "verifier-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let result = root.join("last-install-result.json");
        let args = [
            OsString::from("--msi"),
            root.join("unverified.msi").into_os_string(),
            "--version".into(),
            "10.0.0".into(),
            "--core-pid".into(),
            "0".into(),
            "--workbench-pid".into(),
            "0".into(),
            "--install-root".into(),
            root.clone().into_os_string(),
            "--workbench".into(),
            root.join("absent.exe").into_os_string(),
            "--log".into(),
            root.join("install.log").into_os_string(),
            "--result".into(),
            result.clone().into_os_string(),
        ];
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("unverified.msi"), b"unsigned fixture").unwrap();
        #[cfg(windows)]
        if error == "rejected signer" {
            for failure in [
                run_update_helper(args.clone()),
                run_update_helper_with_verifier(args.clone(), |_| Ok(())),
            ] {
                assert!(failure.unwrap_err().contains("Authenticode"));
            }
        }
        let failure = run_update_helper_with_verifier(args, |path| {
            assert_eq!(path, root.join("unverified.msi"));
            Err(error.into())
        })
        .unwrap_err();
        assert_eq!(failure, error);
        let recorded: InstallResult =
            serde_json::from_slice(&std::fs::read(result).unwrap()).unwrap();
        assert_eq!(recorded.status, "failed");
        assert_eq!(recorded.exit_code, -1);
        assert_eq!(recorded.message, error);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn verifier_rejection_waits_for_running_product_shutdown_before_restarting() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/audit-tests")
        .join(format!(
            "verifier-shutdown-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let result = root.join("last-install-result.json");
    let args = HelperArgs {
        msi: root.join("unverified.msi"),
        version: "10.0.0".into(),
        core_pid: 4242,
        workbench_pid: 4343,
        install_root: root.clone(),
        workbench: root.join("absent.exe"),
        log: root.join("install.log"),
        result: result.clone(),
    };
    let steps = std::cell::RefCell::new(Vec::new());
    let error = run_update_helper_with_hooks(
        &args,
        |_| Err("rejected signer".into()),
        |_, _, _: &()| panic!("identity check must not run after signer rejection"),
        |_| {
            assert!(
                result.is_file(),
                "failure result must be persisted before waiting for shutdown"
            );
            steps.borrow_mut().push("wait_shutdown");
            Ok(())
        },
        |_, _| panic!("msiexec must not run after signer rejection"),
        |_| steps.borrow_mut().push("restart"),
    )
    .unwrap_err();
    assert_eq!(error, "rejected signer");
    assert_eq!(*steps.borrow(), vec!["wait_shutdown", "restart"]);

    let mut shutdown_calls = 0usize;
    let mut restarted = false;
    let timeout = run_update_helper_with_hooks(
        &args,
        |_| Ok(()),
        |_, _, _| {
            Ok(InstallerIdentity {
                product_name: EXPECTED_PRODUCT_NAME.into(),
                product_version: "10.0.0".into(),
                upgrade_code: EXPECTED_UPGRADE_CODE.into(),
                per_user: true,
            })
        },
        |_| {
            shutdown_calls += 1;
            Err("shutdown timeout".into())
        },
        |_, _| panic!("msiexec must not run after shutdown failure"),
        |_| restarted = true,
    )
    .unwrap_err();
    assert_eq!(timeout, "shutdown timeout");
    assert_eq!(shutdown_calls, 1);
    assert!(restarted);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn auxiliary_process_selection_is_confined_to_install_components() {
    let root = Path::new(r"C:\Apps\HLS");
    for path in [
        r"C:\Apps\HLS\HLSDownloaderPresenter.exe",
        r"C:\Apps\HLS\hls-downloader-presenter.exe",
        r"C:\Apps\HLS\bin\HLSDownloaderNativeHost.exe",
        r"C:\Apps\HLS\bin\hls-downloader-native-host.exe",
        r"\\?\C:\Apps\HLS\HLSDownloaderPresenter.exe",
    ] {
        assert!(
            should_terminate_auxiliary_process(Path::new(path), root, 12, 99),
            "{path}"
        );
    }
    for path in [
        r"C:\Other\HLSDownloaderPresenter.exe",
        r"C:\Apps\HLS2\HLSDownloaderPresenter.exe",
        r"C:\Apps\HLS\other.exe",
        r"C:\Apps\HLS\..\Other\HLSDownloaderPresenter.exe",
    ] {
        assert!(
            !should_terminate_auxiliary_process(Path::new(path), root, 12, 99),
            "{path}"
        );
    }
    let exe = Path::new(r"C:\Apps\HLS\HLSDownloaderPresenter.exe");
    assert!(!should_terminate_auxiliary_process(
        exe,
        Path::new(""),
        12,
        99
    ));
    assert!(!should_terminate_auxiliary_process(exe, root, 99, 99));
    assert!(!should_terminate_auxiliary_process(exe, root, 0, 99));
    #[cfg(windows)]
    {
        assert!(should_terminate_auxiliary_process(
            Path::new(r"c:/apps/hls/HLSdownloaderPRESENTER.exe"),
            root,
            12,
            99
        ));
        assert!(should_terminate_auxiliary_process(
            Path::new(r"\\?\UNC\server\share\HLS\HLSDownloaderPresenter.exe"),
            Path::new(r"\\server\share\HLS"),
            12,
            99
        ));
        assert!(should_terminate_auxiliary_process(
            Path::new(r"\\?\unc\server\share\HLS\HLSDownloaderPresenter.exe"),
            Path::new(r"\\server\share\HLS"),
            12,
            99
        ));
        assert!(!should_terminate_auxiliary_process(
            Path::new(r"server\share\HLS\HLSDownloaderPresenter.exe"),
            Path::new(r"\\server\share\HLS"),
            12,
            99
        ));
    }
}
#[test]
fn cover_install_uses_passive_msi_without_forcing_a_reboot() {
    let msi = Path::new(r"C:\测试 更新\HLSDownloader-7.1.0-Windows-x64.msi");
    let log = Path::new(r"C:\测试 更新\HLSDownloader-7.1.0-Windows-x64.install.log");
    let args: Vec<String> = msiexec_args(msi, log)
        .into_iter()
        .map(|item| item.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args[0], "/i");
    assert_eq!(args[1], msi.display().to_string());
    assert!(args.contains(&"/passive".into()));
    assert!(args.contains(&"/norestart".into()));
    assert!(args.contains(&"REBOOT=ReallySuppress".into()));
    assert_eq!(args.last().unwrap(), &log.display().to_string());
}

#[cfg(windows)]
#[test]
#[ignore = "invokes Windows Installer on the local machine"]
fn current_user_installer_returns_the_real_exit_code() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
        MsiQueryProductStateW, INSTALLSTATE_UNKNOWN,
    };
    let product = OsString::from("{68FD814E-9C02-44F9-996D-0C0712157452}");
    let wide: Vec<u16> = product.encode_wide().chain(Some(0)).collect();
    assert_eq!(
        unsafe { MsiQueryProductStateW(wide.as_ptr()) },
        INSTALLSTATE_UNKNOWN
    );
    // 未安装的产品只返回 1605，不会改动现有产品；同时覆盖参数和进程等待。
    assert_eq!(
        run_msiexec_once(&["/x".into(), product, "/qn".into(), "/norestart".into()]).unwrap(),
        1605
    );
}

#[cfg(windows)]
#[test]
fn authenticode_rejects_unsigned_update_payload() {
    let path = std::env::temp_dir().join(format!(
        "hls-updater-unsigned-{}-{}.msi",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, b"unsigned update fixture").unwrap();
    let error = verify_installer_authenticode(&path, None).unwrap_err();
    assert!(error.contains("Authenticode"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn installer_identity_rejects_another_product_version_or_upgrade_family() {
    let valid = InstallerIdentity {
        product_name: EXPECTED_PRODUCT_NAME.into(),
        product_version: "7.1.0".into(),
        upgrade_code: EXPECTED_UPGRADE_CODE.to_ascii_lowercase(),
        per_user: true,
    };
    assert!(validate_installer_identity_fields(&valid, "v7.1.0").is_ok());
    assert!(validate_installer_identity_fields(&valid, "v7.1.0-r3").is_ok());
    assert!(validate_installer_identity_fields(&valid, "v7.1.0-preview").is_err());
    let mut invalid = valid.clone();
    invalid.product_name = "AnotherDownloader".into();
    assert!(validate_installer_identity_fields(&invalid, "7.1.0").is_err());
    invalid = valid.clone();
    invalid.product_version = "7.2.0".into();
    assert!(validate_installer_identity_fields(&invalid, "7.1.0").is_err());
    invalid = valid;
    invalid.upgrade_code = "{00000000-0000-0000-0000-000000000000}".into();
    assert!(validate_installer_identity_fields(&invalid, "7.1.0").is_err());
    let invalid_context = InstallerIdentity {
        product_name: EXPECTED_PRODUCT_NAME.into(),
        product_version: "7.1.0".into(),
        upgrade_code: EXPECTED_UPGRADE_CODE.into(),
        per_user: false,
    };
    assert!(validate_installer_identity_fields(&invalid_context, "7.1.0").is_err());
}

#[test]
fn installer_exit_codes_preserve_success_reboot_busy_and_fatal_results() {
    assert_eq!(installer_exit_status(0).0, "success");
    assert_eq!(installer_exit_status(3010).0, "success");
    assert_eq!(installer_exit_status(1641).0, "success");
    assert!(installer_exit_status(1618).1.contains("另一项"));
    assert!(installer_exit_status(1603).1.contains("安装日志"));
    assert_eq!(installer_exit_status(5).0, "failed");
}

#[test]
fn installer_waits_for_busy_windows_installer_and_stops_on_fatal_exit() {
    let mut busy_then_success = vec![1618, 1618, 0].into_iter();
    let mut waits = 0;
    let result =
        run_installer_with(|| Ok(busy_then_success.next().unwrap()), || waits += 1).unwrap();
    assert_eq!(result, 0);
    assert_eq!(waits, 2);

    let mut calls = 0;
    let result = run_installer_with(
        || {
            calls += 1;
            Ok(1603)
        },
        || panic!("fatal installer exit must not be retried"),
    )
    .unwrap();
    assert_eq!(result, 1603);
    assert_eq!(calls, 1);
}

#[cfg(windows)]
#[test]
fn windows_signer_extraction_rejects_unsigned_payload() {
    let path = std::env::temp_dir().join(format!(
        "hls-updater-signer-unsigned-{}-{}.msi",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, b"unsigned signer fixture").unwrap();
    let package = lock_update_package(&path).unwrap();
    assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
    assert!(std::fs::remove_file(&path).is_err());
    let error = verify_installer_authenticode(&path, Some(&package)).unwrap_err();
    drop(package);
    assert!(error.contains("Authenticode"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn helper_gate_reads_the_msi_argument_without_changing_argument_order() {
    let args = [
        "--version",
        "7.0.2",
        "--msi",
        r"C:\Temp\HLSDownloader.msi",
        "--core-pid",
        "0",
        "--workbench-pid",
        "0",
        "--install-root",
        "app",
        "--workbench",
        "app.exe",
        "--log",
        "install.log",
        "--result",
        "result.json",
    ];
    let parsed = parse_helper_args(args.into_iter().map(OsString::from)).unwrap();
    assert_eq!(parsed.msi, Path::new(r"C:\Temp\HLSDownloader.msi"));
}

#[test]
fn helper_arguments_keep_unicode_paths_and_reject_missing_values() {
    let args = parse_helper_args(
        [
            "--msi",
            r"A:\测试\更新.msi",
            "--version",
            "7.1.0",
            "--core-pid",
            "10",
            "--workbench-pid",
            "11",
            "--install-root",
            r"A:\测试\应用",
            "--workbench",
            r"A:\测试\应用\HLSDownloader.exe",
            "--log",
            r"A:\测试\更新.log",
            "--result",
            r"A:\测试\result.json",
        ]
        .into_iter()
        .map(OsString::from),
    )
    .unwrap();
    assert_eq!(args.msi, PathBuf::from(r"A:\测试\更新.msi"));
    assert_eq!(args.core_pid, 10);
    assert_eq!(args.workbench_pid, 11);
    assert!(parse_helper_args([OsString::from("--msi")]).is_err());
}

#[test]
fn install_result_is_utf8_without_bom_and_round_trips() {
    let root = std::env::temp_dir().join(format!(
        "hls-updater-result-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = root.join("result.json");
    let expected = InstallResult {
        version: "7.1.0".into(),
        status: "failed".into(),
        exit_code: 1603,
        message: "安装失败".into(),
        install_log: r"C:\Temp\安装.log".into(),
    };
    write_install_result(&path, &expected).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.starts_with(&[0xef, 0xbb, 0xbf]));
    assert_eq!(
        serde_json::from_slice::<InstallResult>(&bytes).unwrap(),
        expected
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_install_result_interrupted_mid_publish_is_still_reported() {
    // The old publish order was remove-then-rename. A helper killed between
    // those two steps left the published file already deleted and the result
    // only in its `.part` sidecar, so take_install_result reported nothing and
    // the workbench was never told the upgrade had failed. Rebuild exactly that
    // on-disk state and require the result to survive it.
    let root = std::env::temp_dir().join(format!(
        "hls-updater-part-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = root.join("last-install-result.json");
    let expected = InstallResult {
        version: "7.1.0".into(),
        status: "failed".into(),
        exit_code: 1603,
        message: "覆盖升级未完成".into(),
        install_log: r"C:\Temp\upgrade.log".into(),
    };
    write_install_result(&path, &expected).unwrap();
    // Recreate the interrupted state: the published file is gone and the result
    // is left only in the `.part` sidecar the rename would have consumed.
    let sidecar = path.with_extension("json.part");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&sidecar, serde_json::to_vec_pretty(&expected).unwrap()).unwrap();
    assert!(sidecar.is_file(), "the sidecar must hold the result");

    assert_eq!(
        take_install_result_at(&path).unwrap(),
        Some(expected),
        "an upgrade interrupted mid-publish must still report its outcome"
    );
    // Consuming the result must not leave the sidecar behind for a re-read.
    assert!(!sidecar.is_file());
    assert_eq!(take_install_result_at(&path).unwrap(), None);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn real_msi_identity_is_verified_when_fixture_is_configured() {
    let Some(path) = std::env::var_os("HLS_TEST_UPDATE_MSI").map(PathBuf::from) else {
        return;
    };
    let version = std::env::var("HLS_TEST_UPDATE_VERSION").unwrap_or_else(|_| "7.0.0".into());
    let identity = read_msi_identity(&path).unwrap();
    assert_eq!(identity.product_name, EXPECTED_PRODUCT_NAME);
    assert_eq!(identity.product_version, version);
    if std::env::var("HLS_TEST_EXPECT_PER_USER").ok().as_deref() == Some("1") {
        assert!(verify_installer_identity(&path, &version).is_ok());
    } else {
        assert!(!identity.per_user);
        assert!(verify_installer_identity(&path, &version)
            .unwrap_err()
            .contains("每用户安装上下文"));
    }
}

#[test]
fn release_signer_requires_a_valid_primary_and_reviewed_rollovers() {
    let primary = "0123456789ABCDEF0123456789ABCDEF01234567";
    let other = "123456789ABCDEF0123456789ABCDEF012345678";
    use super::signer_policy::{authorize_release_signer, SIGNER_TRUST_JSON};
    let policy = SIGNER_TRUST_JSON;
    assert!(authorize_release_signer(primary, Some(primary), policy).is_ok());
    assert!(authorize_release_signer(primary, None, policy).is_err());
    let mut policy: serde_json::Value = serde_json::from_str(policy).unwrap();
    policy["rollover_signers"] = serde_json::json!([]);
    assert!(authorize_release_signer(other, Some(primary), &policy.to_string()).is_err());
    policy["rollover_signers"] = serde_json::json!([{"thumbprint":other, "reason":"rotation"}]);
    assert!(authorize_release_signer(other, Some(primary), &policy.to_string()).is_ok());
    policy["rollover_signers"][0]["reason"] = serde_json::json!("");
    assert!(authorize_release_signer(primary, Some(primary), &policy.to_string()).is_err());
}

#[test]
fn per_machine_and_ambiguous_dual_context_msi_are_rejected() {
    assert!(msi_properties_are_per_user(None, None));
    assert!(msi_properties_are_per_user(Some("2"), Some("1")));
    assert!(!msi_properties_are_per_user(Some("2"), None));
    assert!(!msi_properties_are_per_user(Some("1"), Some("1")));
}

#[test]
fn concurrent_consumers_acknowledge_a_result_once() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/audit-tests")
        .join(format!("result-consumers-{}", std::process::id()));
    let path = root.join("result.json");
    let result = InstallResult {
        version: "1".into(),
        status: "success".into(),
        exit_code: 0,
        message: String::new(),
        install_log: String::new(),
    };
    write_install_result(&path, &result).unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let consume = || {
            barrier.wait();
            take_install_result_at(&path).unwrap()
        };
        let other = scope.spawn(consume);
        let results = [consume(), other.join().unwrap()];
        assert_eq!(
            results.into_iter().flatten().collect::<Vec<_>>(),
            vec![result]
        );
    });
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn corrupt_install_result_falls_back_to_valid_sidecar_and_never_wedges_subsequent_reads() {
    let root = std::env::temp_dir().join(format!(
        "hls-updater-corrupt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("last-install-result.json");
    let sidecar = path.with_extension("json.part");
    assert!(!has_pending_install_result_at(&path));
    let _ = has_pending_install_result();

    let expected = InstallResult {
        version: "10.2.0".into(),
        status: "success".into(),
        exit_code: 0,
        message: "ok".into(),
        install_log: r"C:\Temp\install.log".into(),
    };

    // 1. Valid main file + stale sidecar: returns main result and cleans up both files.
    write_install_result(&path, &expected).unwrap();
    std::fs::write(&sidecar, b"{corrupt stale sidecar").unwrap();
    assert!(has_pending_install_result_at(&path));
    assert_eq!(
        take_install_result_at(&path).unwrap(),
        Some(expected.clone())
    );
    assert!(!path.exists());
    assert!(!sidecar.exists());
    assert!(!has_pending_install_result_at(&path));

    // 2. Corrupt main file + valid sidecar: removes corrupt main, recovers sidecar, cleans up sidecar.
    std::fs::write(&path, b"{truncated").unwrap();
    std::fs::write(&sidecar, serde_json::to_vec_pretty(&expected).unwrap()).unwrap();
    assert!(has_pending_install_result_at(&path));
    assert_eq!(take_install_result_at(&path).unwrap(), Some(expected));
    assert!(!path.exists());
    assert!(!sidecar.exists());
    assert_eq!(take_install_result_at(&path).unwrap(), None);

    // 3. Corrupt main file + corrupt sidecar: removes both and returns Err once, then Ok(None).
    std::fs::write(&path, b"not-json").unwrap();
    std::fs::write(&sidecar, b"also-not-json").unwrap();
    assert!(take_install_result_at(&path).is_err());
    assert!(!path.exists());
    assert!(!sidecar.exists());
    assert_eq!(take_install_result_at(&path).unwrap(), None);

    // 4. Corrupt main file only: removes corrupt file and never wedges next call.
    std::fs::write(&path, b"").unwrap();
    assert!(take_install_result_at(&path).is_err());
    assert!(!path.exists());
    assert_eq!(take_install_result_at(&path).unwrap(), None);

    // 5. Missing main file + corrupt sidecar: removes corrupt sidecar and never wedges next call.
    std::fs::write(&sidecar, b"{bad").unwrap();
    assert!(has_pending_install_result_at(&path));
    assert!(take_install_result_at(&path).is_err());
    assert!(!sidecar.exists());
    assert_eq!(take_install_result_at(&path).unwrap(), None);

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn product_shutdown_allows_graceful_exit_before_force_terminating_auxiliary_processes() {
    use std::cell::Cell;

    // 1. Core exits at 400ms, UI + Presenter exit at 800ms after WM_CLOSE -> zero TerminateProcess!
    let now = Cell::new(Duration::ZERO);
    let ui_close_calls = Cell::new(0usize);
    let aux_close_calls = Cell::new(0usize);
    let terminate_calls = Cell::new(0usize);
    wait_for_product_shutdown_with(
        PRODUCT_SHUTDOWN_TIMEOUT,
        PRODUCT_AUXILIARY_GRACE_PERIOD,
        PRODUCT_UI_CLOSE_DELAY,
        PRODUCT_SHUTDOWN_POLL_INTERVAL,
        || now.get(),
        |step| now.set(now.get() + step),
        || now.get() < Duration::from_millis(400),
        || now.get() < Duration::from_millis(800),
        || now.get() < Duration::from_millis(800),
        || ui_close_calls.set(ui_close_calls.get() + 1),
        || aux_close_calls.set(aux_close_calls.get() + 1),
        || terminate_calls.set(terminate_calls.get() + 1),
    )
    .unwrap();
    assert_eq!(now.get(), Duration::from_millis(800));
    assert!(ui_close_calls.get() >= 1);
    assert!(aux_close_calls.get() >= 1);
    assert_eq!(
        terminate_calls.get(),
        0,
        "graceful exit within 5s must never invoke TerminateProcess"
    );

    // 2. Auxiliary process lingers past 5s grace window -> WM_CLOSE + 200ms wait, then TerminateProcess!
    let now = Cell::new(Duration::ZERO);
    let aux_alive = Cell::new(true);
    let events = std::cell::RefCell::new(Vec::<(u128, &'static str)>::new());
    wait_for_product_shutdown_with(
        PRODUCT_SHUTDOWN_TIMEOUT,
        PRODUCT_AUXILIARY_GRACE_PERIOD,
        PRODUCT_UI_CLOSE_DELAY,
        PRODUCT_SHUTDOWN_POLL_INTERVAL,
        || now.get(),
        |step| now.set(now.get() + step),
        || false,
        || false,
        || aux_alive.get(),
        || {
            events
                .borrow_mut()
                .push((now.get().as_millis(), "close_ui"))
        },
        || {
            events
                .borrow_mut()
                .push((now.get().as_millis(), "close_aux"))
        },
        || {
            events
                .borrow_mut()
                .push((now.get().as_millis(), "terminate_aux"));
            aux_alive.set(false);
        },
    )
    .unwrap();
    let recorded = events.borrow();
    let terminate_entries: Vec<_> = recorded
        .iter()
        .filter(|(_, action)| *action == "terminate_aux")
        .collect();
    assert_eq!(terminate_entries.len(), 1);
    assert!(
        terminate_entries[0].0 >= 5_200,
        "expected TerminateProcess only after 5s grace + 200ms close wait, got {:?}",
        *recorded
    );

    // 3. Core wedged past total timeout -> fails cleanly with timeout error.
    let now = Cell::new(Duration::ZERO);
    let err = wait_for_product_shutdown_with(
        Duration::from_secs(6),
        PRODUCT_AUXILIARY_GRACE_PERIOD,
        PRODUCT_UI_CLOSE_DELAY,
        PRODUCT_SHUTDOWN_POLL_INTERVAL,
        || now.get(),
        |step| now.set(now.get() + step),
        || true,
        || false,
        || false,
        || {},
        || {},
        || {},
    )
    .unwrap_err();
    assert!(err.contains("未能安全退出"), "{err}");
}
