use super::*;
use std::sync::mpsc;

#[test]
fn ftp_path_preserves_embedded_scheme_separator() {
    assert_eq!(
        parse_ftp_url("ftp://files.test/pub/http://archive/item")
            .unwrap()
            .path,
        "/pub/http://archive/item"
    );
}

#[test]
fn parses_userinfo_and_ftps_port() {
    let target = parse_ftp_url("ftps://alice:secret@files.example/pub/a.bin").unwrap();
    assert_eq!(target.host, "files.example");
    assert_eq!(target.port, 990);
    assert_eq!(target.user, "alice");
    assert_eq!(target.path, "/pub/a.bin");
    assert!(target.tls);
    let explicit = parse_ftp_url("ftps://files.example:21/a.bin").unwrap();
    assert_eq!(explicit.port, 21);
    assert!(explicit.tls);
    let ipv6 = parse_ftp_url("ftp://alice:secret@[::1]:2121/file.bin").unwrap();
    assert_eq!(ipv6.host, "::1");
    assert_eq!(ipv6.port, 2121);
    assert_eq!(parse_ftp_url("ftps://[::1]/a").unwrap().port, 990);
    for invalid in [
        "ftp://[::1/a",
        "ftp://[::1]x/a",
        "ftp://[host]/a",
        "ftp://::1/a",
    ] {
        assert!(parse_ftp_url(invalid).is_err(), "{invalid}");
    }
    assert!(parse_ftp_url("ftp://files.example:notaport/a.bin").is_err());
    assert!(parse_ftp_url("ftp://files.example:0/a.bin").is_err());
    assert!(parse_ftp_url("ftp://files.example/a.bin\r\nSITE EXEC x").is_err());
    assert!(parse_ftp_url("ftp://alice\r\nPASS x@files.example/a.bin").is_err());
    let at = parse_ftp_url("ftp://alice:p@ss@files.example:2121/pub/a.bin").unwrap();
    assert_eq!(at.user, "alice");
    assert_eq!(at.password, "p@ss");
    assert_eq!(at.host, "files.example");
    assert_eq!(at.port, 2121);
    let encoded =
        parse_ftp_url("ftp://alice%40team:p%3Ass@files.example/%E6%B5%8B%E8%AF%95/a%20b.bin")
            .unwrap();
    assert_eq!(encoded.user, "alice@team");
    assert_eq!(encoded.password, "p:ss");
    assert_eq!(encoded.path, "/测试/a b.bin");
    assert!(parse_ftp_url("ftp://alice%0d%0aPASS%20x@files.example/a.bin").is_err());
    assert!(parse_ftp_url("ftp://files.example/a%0d%0aSITE%20EXEC%20x").is_err());
    for malformed in [
        "ftp://files.example/a%",
        "ftp://files.example/a%2",
        "ftp://files.example/a%GG.bin",
        "ftp://alice%GG@files.example/a.bin",
    ] {
        let error = parse_ftp_url(malformed).unwrap_err();
        assert!(error.contains("percent escape"), "{malformed}: {error}");
    }
    let invalid_utf8 = parse_ftp_url("ftp://files.example/a%FF.bin").unwrap_err();
    assert!(invalid_utf8.contains("valid UTF-8"), "{invalid_utf8}");

    // Unencoded '?' or '#' inside user:pass must stay in credentials, while '?'/'#'/'@' in host are rejected.
    let unencoded_creds =
        parse_ftp_url("ftp://alice:p?ss#word@Files.Example:2121/pub/a.bin").unwrap();
    assert_eq!(unencoded_creds.user, "alice");
    assert_eq!(unencoded_creds.password, "p?ss#word");
    assert_eq!(unencoded_creds.host, "files.example");
    assert_eq!(unencoded_creds.port, 2121);
    assert_eq!(unencoded_creds.path, "/pub/a.bin");
    for bad_host in [
        "ftp://files.example?bad/a.bin",
        "ftp://files.example#bad/a.bin",
        "ftp://files.example?bad",
        "ftp://files.example#bad",
    ] {
        assert!(parse_ftp_url(bad_host).is_err(), "{bad_host}");
    }
}

#[test]
fn pasv_uses_only_the_port_and_rejects_zero() {
    assert_eq!(
        parse_pasv_port("227 Entering Passive Mode (10,0,0,1,20,80)").unwrap(),
        20 * 256 + 80
    );
    assert_eq!(
        parse_pasv_port("227 Entering Passive Mode (127,0,0,1,4,1)").unwrap(),
        1025
    );
    assert!(parse_pasv_port("227 Entering Passive Mode (169,254,169,254,0,0)").is_err());
    assert!(parse_pasv_port("227 no-parens").is_err());
    for tuple in [
        "1,2,3,4,5,256",
        "1,2,3,4,256,5",
        "1,2,3,4,bad,5,6",
        "1,2,3,4,5,6,7",
        "1,2,3,4,5",
        "1,2,3,4,-1,5",
    ] {
        assert!(
            parse_pasv_port(&format!("227 Passive ({tuple})")).is_err(),
            "{tuple}"
        );
    }
    assert!(parse_pasv_port("227 ) before (").is_err());
}

#[test]
fn epsv_requires_empty_address_fields_and_valid_port() {
    for delimiter in ['|', '!', '(', ')', '1'] {
        let reply = format!("229 Passive ({delimiter}{delimiter}{delimiter}6446{delimiter})");
        assert_eq!(parse_epsv_port(&reply).unwrap(), 6446, "{reply}");
    }
    for tuple in [
        "",
        "|||",
        "|||0|",
        "|||65536|",
        "||127.0.0.1|6446|",
        "|1||6446|",
        "|||+6446|",
        "||| 6446|",
        "|||6446!",
        "   6446 ",
        "ééé6446é",
    ] {
        assert!(
            parse_epsv_port(&format!("229 Passive ({tuple})")).is_err(),
            "{tuple}"
        );
    }
    assert!(parse_epsv_port("229 ) before (").is_err());
}

#[test]
fn passive_negotiation_prefers_epsv_and_only_falls_back_when_unsupported() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    for (case, epsv_reply, pasv_reply, success) in [
        ("epsv", "229", "", true),
        ("ipv6", "229", "", true),
        ("ipv6-no-pasv", "502 Not implemented", "", false),
        ("legacy-500", "500 Unknown command", "227", true),
        ("legacy-501", "501 Unsupported syntax", "227", true),
        ("legacy-502", "502 Not implemented", "227", true),
        ("legacy-504", "504 Unsupported command", "227", true),
        ("bad-epsv", "229 Passive (|||65536|)", "", false),
        ("epsv-unavailable", "425 Cannot open data", "", false),
        ("epsv-auth", "530 Not logged in", "", false),
        (
            "pasv-unavailable",
            "502 Not implemented",
            "425 Cannot open data",
            false,
        ),
        (
            "bad-pasv",
            "502 Not implemented",
            "227 Passive (127,0,0,1,256,1)",
            false,
        ),
    ] {
        let listener = TcpListener::bind(if case.starts_with("ipv6") {
            "[::1]:0"
        } else {
            "127.0.0.1:0"
        })
        .unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut ctrl, _) = listener.accept().unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            ctrl.write_all(b"220 Ready\r\n").unwrap();
            let mut reader = BufReader::new(ctrl.try_clone().unwrap());
            let mut data_listener = None;
            let mut commands = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let command = line.trim_end();
                commands.push(command.to_string());
                match command {
                    "USER anonymous" => ctrl.write_all(b"230 Logged in\r\n").unwrap(),
                    "TYPE I" => ctrl.write_all(b"200 Binary\r\n").unwrap(),
                    "SIZE /file.bin" => ctrl.write_all(b"213 8\r\n").unwrap(),
                    "MDTM /file.bin" => ctrl.write_all(b"213 20261115000000\r\n").unwrap(),
                    "EPSV" | "PASV" => {
                        let reply = if command == "EPSV" {
                            epsv_reply
                        } else {
                            pasv_reply
                        };
                        if reply == "229" || reply == "227" {
                            let listener = TcpListener::bind((address.ip(), 0)).unwrap();
                            let port = listener.local_addr().unwrap().port();
                            data_listener = Some(listener);
                            if reply == "229" {
                                write!(ctrl, "229 Passive (!!!{port}!)\r\n").unwrap();
                            } else {
                                // A different advertised IP must not redirect the data socket.
                                write!(
                                    ctrl,
                                    "227 Passive (192,0,2,1,{},{})\r\n",
                                    port / 256,
                                    port % 256
                                )
                                .unwrap();
                            }
                        } else {
                            write!(ctrl, "{reply}\r\n").unwrap();
                        }
                    }
                    // Active fallback is attempted but this server implements neither.
                    _ if command.starts_with("EPRT ") || command.starts_with("PORT ") => {
                        ctrl.write_all(b"500 Unknown command\r\n").unwrap()
                    }
                    "RETR /file.bin" => {
                        assert!(success, "{case}: failed negotiation must not retrieve");
                        ctrl.write_all(b"150 Opening data\r\n").unwrap();
                        let (mut data, _) = data_listener.take().unwrap().accept().unwrap();
                        data.write_all(b"AAAABBBB").unwrap();
                        drop(data);
                        ctrl.write_all(b"226 Complete\r\n").unwrap();
                        break;
                    }
                    _ => panic!("{case}: unexpected command {command}"),
                }
            }
            commands
        });
        let root =
            std::env::temp_dir().join(format!("hls-ftp-passive-{}-{case}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.downloading");
        let control = root.join("control");
        std::fs::write(&control, "run").unwrap();
        std::fs::write(&output, b"original").unwrap();
        let result = download_ftp(
            &format!("ftp://{address}/file.bin"),
            &output,
            &control,
            false,
        );
        let commands = server.join().unwrap();
        let bytes = std::fs::read(&output).unwrap();
        let has_state = output.with_extension("ftp-state.json").exists();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(result.is_ok(), success, "{case}: {result:?}");
        assert_eq!(
            commands.iter().any(|item| item == "PASV"),
            !pasv_reply.is_empty(),
            "{case}"
        );
        // Only a refused passive mode (not malformed or auth replies) goes active.
        assert_eq!(
            commands.iter().any(|item| item.starts_with("EPRT ")),
            matches!(
                case,
                "ipv6-no-pasv" | "epsv-unavailable" | "pasv-unavailable"
            ),
            "{case}: {commands:?}"
        );
        assert_eq!(
            commands.iter().any(|item| item.starts_with("PORT ")),
            matches!(case, "epsv-unavailable" | "pasv-unavailable"),
            "{case}: {commands:?}"
        );
        assert_eq!(
            bytes,
            if success { b"AAAABBBB" } else { b"original" },
            "{case}"
        );
        assert!(
            !has_state,
            "{case}: failed negotiation must not change resource identity"
        );
    }
}

#[test]
fn recognizes_single_and_multiline_replies() {
    assert_eq!(reply_code("350 Restarting at 1024\r\n"), Some(350));
    assert!(reply_is_complete(b"220 Ready\r\n").unwrap());
    assert!(!reply_is_complete(b"220-Welcome\r\nfeature line\r\n").unwrap());
    assert!(reply_is_complete(b"220-Welcome\r\nfeature line\r\n220 Ready\r\n").unwrap());
    assert!(reply_is_complete(b"broken\r\n").is_err());
}

#[test]
fn pause_and_cancel_short_circuit_passive_negotiation_and_interrupt_connect() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    for word in ["pause", "cancel"] {
        let expected = if word == "pause" {
            "paused"
        } else {
            "canceled"
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!(
            "hls-ftp-stop-epsv-{}-{word}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.downloading");
        let control = root.join("control");
        std::fs::write(&control, "run").unwrap();
        let ctrl_for_srv = control.clone();
        let server = std::thread::spawn(move || {
            let (mut ctrl, _) = listener.accept().unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            ctrl.write_all(b"220 Ready\r\n").unwrap();
            let mut reader = BufReader::new(ctrl.try_clone().unwrap());
            let mut commands = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim_end().to_string();
                commands.push(cmd.clone());
                match cmd.as_str() {
                    "USER anonymous" => ctrl.write_all(b"230 Logged in\r\n").unwrap(),
                    "TYPE I" => ctrl.write_all(b"200 Binary\r\n").unwrap(),
                    "SIZE /file.bin" => ctrl.write_all(b"213 8\r\n").unwrap(),
                    "MDTM /file.bin" => ctrl.write_all(b"213 20261115000000\r\n").unwrap(),
                    "EPSV" => {
                        std::fs::write(&ctrl_for_srv, word).unwrap();
                        std::thread::sleep(Duration::from_millis(120));
                        let _ = ctrl.write_all(b"502 Not implemented\r\n");
                        break;
                    }
                    _ => break,
                }
            }
            commands
        });
        let err = download_ftp(
            &format!("ftp://{address}/file.bin"),
            &output,
            &control,
            false,
        )
        .unwrap_err();
        let commands = server.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(err, expected);
        assert!(
            !commands
                .iter()
                .any(|c| c == "PASV" || c.starts_with("EPRT") || c.starts_with("PORT")),
            "pause/cancel must not fall back to PASV or active mode: {commands:?}"
        );
    }

    let root = std::env::temp_dir().join(format!(
        "hls-ftp-conn-stop-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let control_path = root.join("control");
    std::fs::write(&control_path, "pause").unwrap();
    let ftp_ctrl = FtpControl {
        proxy: None,
        path: &control_path,
        reason: Cell::new(crate::http_engine::Control::Run),
        checked: Cell::new(Instant::now() - Duration::from_secs(1)),
    };
    let started = Instant::now();
    let res = connect_tcp_interruptible(
        std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
        Duration::from_secs(20),
        &ftp_ctrl,
    );
    let elapsed = started.elapsed();
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(res.unwrap_err(), "paused");
    assert!(
        elapsed < Duration::from_secs(1),
        "interruptible connect took too long: {elapsed:?}"
    );
}

#[test]
fn transfer_reply_checks_fail_closed() {
    assert!(require_reply_code("350 Restarting\r\n", &[350], "REST").is_ok());
    assert!(require_reply_code("500 REST unsupported\r\n", &[350], "REST").is_err());
    assert!(require_reply_code("150 Opening data\r\n", &[125, 150], "RETR").is_ok());
    assert!(require_reply_code(
        "226 Transfer complete\r\n",
        &[226, 250],
        "transfer completion"
    )
    .is_ok());
    assert!(require_reply_code(
        "426 Transfer aborted\r\n",
        &[226, 250],
        "transfer completion"
    )
    .is_err());
}

#[test]
fn session_reply_checks_fail_closed() {
    assert!(require_reply_code("220 Ready\r\n", &[220], "server greeting").is_ok());
    assert!(require_reply_code("120 Try later\r\n", &[220], "server greeting").is_err());
    assert!(require_reply_code("234 AUTH TLS ok\r\n", &[234], "AUTH TLS").is_ok());
    assert!(require_reply_code("534 TLS unavailable\r\n", &[234], "AUTH TLS").is_err());
    assert!(require_reply_code("200 Type set\r\n", &[200], "TYPE I").is_ok());
    assert!(require_reply_code("500 TYPE rejected\r\n", &[200], "TYPE I").is_err());
    assert!(require_reply_code(
        "227 Entering Passive Mode (1,2,3,4,5,6)\r\n",
        &[227],
        "PASV"
    )
    .is_ok());
    assert!(require_reply_code("425 No data connection\r\n", &[227], "PASV").is_err());
}

#[test]
fn resumes_only_the_saved_ftp_resource_version() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    for (case, mtime, body, expect_rest) in [
        (
            "unchanged",
            Some("20261114000100"),
            b"AAAABBBB".as_slice(),
            true,
        ),
        (
            "changed-time",
            Some("20261114000200"),
            b"CCCCDDDD".as_slice(),
            false,
        ),
        ("no-mdtm", None, b"CCCCDDDD".as_slice(), false),
        (
            "invalid-mdtm",
            Some("invalid"),
            b"CCCCDDDD".as_slice(),
            false,
        ),
        (
            "no-size",
            Some("20261114000100"),
            b"CCCCDDDD".as_slice(),
            false,
        ),
        (
            "missing-state",
            Some("20261114000100"),
            b"CCCCDDDD".as_slice(),
            false,
        ),
        (
            "corrupt-state",
            Some("20261114000100"),
            b"CCCCDDDD".as_slice(),
            false,
        ),
        (
            "different-path",
            Some("20261114000100"),
            b"CCCCDDDD".as_slice(),
            false,
        ),
        (
            "changed-size",
            Some("20261114000100"),
            b"CCCCDDDDEEEE".as_slice(),
            false,
        ),
        (
            "rest-unsupported",
            Some("20261114000100"),
            b"AAAABBBB".as_slice(),
            true,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for pass in 0..2 {
                let (mut ctrl, _) = listener.accept().unwrap();
                ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                ctrl.write_all(b"220 Ready\r\n").unwrap();
                let mut reader = BufReader::new(ctrl.try_clone().unwrap());
                let mut data_listener = None;
                let mut offset = 0;
                let mut commands = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let command = line.trim_end();
                    commands.push(command.to_string());
                    if command.starts_with("USER ") {
                        ctrl.write_all(b"230 Logged in\r\n").unwrap();
                    } else if command == "TYPE I" {
                        ctrl.write_all(b"200 Type set\r\n").unwrap();
                    } else if command.starts_with("SIZE ") {
                        if case == "no-size" {
                            ctrl.write_all(b"502 SIZE unsupported\r\n").unwrap();
                        } else {
                            let size = if pass == 0 { 8 } else { body.len() };
                            write!(ctrl, "213 {size}\r\n").unwrap();
                        }
                    } else if command.starts_with("MDTM ") {
                        if let Some(mtime) = mtime {
                            let mtime = if pass == 0 { "20261114000100" } else { mtime };
                            write!(ctrl, "213 {mtime}\r\n").unwrap();
                        } else {
                            ctrl.write_all(b"502 MDTM unsupported\r\n").unwrap();
                        }
                    } else if command == "EPSV" {
                        if case == "unchanged" {
                            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                            let port = listener.local_addr().unwrap().port();
                            data_listener = Some(listener);
                            write!(ctrl, "229 Passive (|||{port}|)\r\n").unwrap();
                        } else {
                            ctrl.write_all(b"502 EPSV unsupported\r\n").unwrap();
                        }
                    } else if command == "PASV" {
                        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                        let port = listener.local_addr().unwrap().port();
                        data_listener = Some(listener);
                        write!(
                            ctrl,
                            "227 Passive (127,0,0,1,{},{})\r\n",
                            port / 256,
                            port % 256
                        )
                        .unwrap();
                    } else if let Some(value) = command.strip_prefix("REST ") {
                        if case == "rest-unsupported" {
                            ctrl.write_all(b"502 REST unsupported\r\n").unwrap();
                        } else {
                            offset = value.parse::<usize>().unwrap();
                            ctrl.write_all(b"350 Restarting\r\n").unwrap();
                        }
                    } else if command.starts_with("RETR ") {
                        ctrl.write_all(b"150 Opening data\r\n").unwrap();
                        let (mut data, _) = data_listener.take().unwrap().accept().unwrap();
                        data.write_all(if pass == 0 { b"AAAA" } else { &body[offset..] })
                            .unwrap();
                        drop(data);
                        ctrl.write_all(if pass == 0 {
                            b"426 Transfer aborted\r\n"
                        } else {
                            b"226 Transfer complete\r\n"
                        })
                        .unwrap();
                        break;
                    } else {
                        panic!("unexpected FTP command: {command}");
                    }
                }
                requests.push(commands);
            }
            requests
        });
        let root =
            std::env::temp_dir().join(format!("hls-ftp-resume-{}-{case}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.downloading");
        let control = root.join("control");
        std::fs::write(&control, "run").unwrap();
        let url = format!("ftp://alice:secret@{address}/file.bin");
        let first = download_ftp(&url, &output, &control, true);
        assert!(
            first.is_err(),
            "first response was deliberately interrupted"
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"AAAA");
        let state_path = output.with_extension("ftp-state.json");
        if case == "missing-state" {
            let _ = std::fs::remove_file(&state_path);
        } else if case == "corrupt-state" {
            std::fs::write(&state_path, "{broken").unwrap();
        }
        let state = std::fs::read_to_string(&state_path).unwrap_or_default();
        let next_url = if case == "different-path" {
            url.replace("file.bin", "other.bin")
        } else {
            url
        };
        let result = download_ftp(&next_url, &output, &control, true);
        let requests = server.join().unwrap();
        let received = std::fs::read(&output).unwrap();
        let state_remains = state_path.exists();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(result.unwrap(), body.len() as u64, "{case}");
        assert_eq!(
            received, body,
            "{case}: must not splice old and new file bytes"
        );
        assert_eq!(
            requests[1].iter().any(|line| line == "REST 4"),
            expect_rest,
            "{case}"
        );
        if expect_rest {
            let rest = requests[1]
                .iter()
                .position(|line| line == "REST 4")
                .unwrap();
            assert!(
                requests[1][rest + 1].starts_with("RETR "),
                "{case}: REST must immediately precede RETR"
            );
        }
        assert!(
            !state.contains("secret"),
            "resume metadata must not persist FTP passwords"
        );
        assert!(
            !state_remains,
            "{case}: completed transfer must remove resume metadata"
        );
    }
}

fn spawn_stalled_ftp_server(
    phase: &'static str,
) -> (
    u16,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stalled_tx, stalled_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut ctrl, _) = listener.accept().unwrap();
        ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let stall = || {
            stalled_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        };
        if phase == "greeting" {
            stall();
            return;
        }
        ctrl.write_all(b"220 Ready\r\n").unwrap();
        let mut reader = std::io::BufReader::new(ctrl.try_clone().unwrap());
        let mut data_listener = None;
        loop {
            let mut line = String::new();
            if std::io::BufRead::read_line(&mut reader, &mut line).unwrap_or(0) == 0 {
                break;
            }
            let command = line.trim_end().to_ascii_uppercase();
            if command.split_whitespace().next() == Some(phase) {
                stall();
                break;
            }
            if command.starts_with("USER ") {
                ctrl.write_all(b"331 Password required\r\n").unwrap();
            } else if command == "PASS" || command.starts_with("PASS ") {
                ctrl.write_all(b"230 Logged in\r\n").unwrap();
            } else if command == "AUTH TLS" {
                ctrl.write_all(b"234 Begin TLS\r\n").unwrap();
                let mut tls_header = [0u8; 5];
                reader.read_exact(&mut tls_header).unwrap();
                assert_eq!(tls_header[0], 22, "client must start a TLS handshake");
                stall();
                break;
            } else if command == "TYPE I" {
                ctrl.write_all(b"200 Type set\r\n").unwrap();
            } else if command.starts_with("SIZE ") {
                ctrl.write_all(b"213 8\r\n").unwrap();
            } else if command.starts_with("MDTM ") {
                ctrl.write_all(b"213 20261116000000\r\n").unwrap();
            } else if command == "EPSV" {
                ctrl.write_all(b"502 EPSV unsupported\r\n").unwrap();
            } else if command == "PASV" {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let data_port = listener.local_addr().unwrap().port();
                data_listener = Some(listener);
                ctrl.write_all(
                    format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        data_port / 256,
                        data_port % 256
                    )
                    .as_bytes(),
                )
                .unwrap();
            } else if command.starts_with("REST ") {
                ctrl.write_all(b"350 Restarting\r\n").unwrap();
            } else if command.starts_with("RETR ") {
                ctrl.write_all(b"150 Opening data\r\n").unwrap();
                let (mut data, _) = data_listener.take().unwrap().accept().unwrap();
                if phase == "data" {
                    stall();
                } else {
                    data.write_all(b"AAAABBBB").unwrap();
                    // Signal EOF, then wait for the client to close its data socket.
                    // This confirms the output is written before testing the final reply stall.
                    data.shutdown(std::net::Shutdown::Write).unwrap();
                    data.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    assert_eq!(data.read(&mut [0u8; 1]).unwrap(), 0);
                    drop(data);
                    assert_eq!(phase, "completion");
                    stall();
                }
                break;
            } else {
                panic!("unexpected FTP command: {command}");
            }
        }
    });
    (port, stalled_rx, release_tx, server)
}

fn assert_stalled_transfer_interrupts(phase: &'static str, action: &str) {
    let (port, stalled_rx, release_tx, server) = spawn_stalled_ftp_server(phase);
    let root = std::env::temp_dir().join(format!(
        "hls-v7-ftp-stall-{}-{}-{phase}-{action}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let output = root.join("payload.downloading");
    let control = root.join("control");
    std::fs::write(&control, "run").unwrap();
    std::fs::write(&output, b"keep").unwrap();
    let worker_output = output.clone();
    let worker_control = control.clone();
    let scheme = if phase == "tls" || phase == "AUTH" {
        "ftps"
    } else {
        "ftp"
    };
    let url = format!("{scheme}://127.0.0.1:{port}/file.bin");
    if phase == "REST" {
        let target = parse_ftp_url(&url).unwrap();
        let state = ResumeState {
            version: 1,
            host: target.host,
            port: target.port,
            user: target.user,
            path: target.path,
            tls: target.tls,
            total: 8,
            modified: "20261116000000".into(),
        };
        std::fs::write(
            output.with_extension("ftp-state.json"),
            serde_json::to_vec(&SingleCheckpoint {
                resource: state,
                offset: 4,
            })
            .unwrap(),
        )
        .unwrap();
    }
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = download_ftp(&url, &worker_output, &worker_control, true);
        result_tx.send(result).unwrap();
    });
    stalled_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("FTP did not enter the requested stalled phase");
    let started = std::time::Instant::now();
    std::fs::write(&control, action).unwrap();
    let observed = result_rx.recv_timeout(Duration::from_secs(2));
    release_tx.send(()).unwrap();
    worker.join().unwrap();
    server.join().unwrap();
    let bytes = std::fs::read(&output).unwrap();
    let _ = std::fs::remove_dir_all(root);
    let error = observed
        .unwrap_or_else(|error| panic!("{phase}/{action}: FTP stop waited for the server: {error}"))
        .unwrap_err();
    assert_eq!(
        error,
        if action == "pause" {
            "paused"
        } else {
            "canceled"
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{phase}: {action} took too long to interrupt FTP: {:?}",
        started.elapsed()
    );
    if phase == "data" {
        assert!(bytes.is_empty() || bytes == b"keep");
    } else {
        assert_eq!(
            bytes,
            if phase == "completion" {
                b"AAAABBBB".as_slice()
            } else {
                b"keep".as_slice()
            },
            "{phase}: do not modify output before transfer acceptance"
        );
    }
}

#[test]
fn stalled_data_channel_observes_pause_and_cancel_promptly() {
    assert_stalled_transfer_interrupts("data", "pause");
    assert_stalled_transfer_interrupts("data", "cancel");
}

#[test]
fn stalled_control_phases_observe_pause_and_cancel_promptly() {
    for phase in [
        "greeting",
        "USER",
        "PASS",
        "TYPE",
        "SIZE",
        "MDTM",
        "EPSV",
        "PASV",
        "REST",
        "RETR",
        "completion",
    ] {
        for action in ["pause", "cancel"] {
            assert_stalled_transfer_interrupts(phase, action);
        }
    }
}

#[test]
#[cfg(windows)]
fn stalled_control_tls_handshake_observes_pause_and_cancel_promptly() {
    for phase in ["AUTH", "tls"] {
        for action in ["pause", "cancel"] {
            assert_stalled_transfer_interrupts(phase, action);
        }
    }
}

#[test]
fn stopped_transfer_preserves_output_without_opening_a_connection() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let root = std::env::temp_dir().join(format!("hls-ftp-prestop-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let output = root.join("payload.downloading");
    let control = root.join("control");
    std::fs::write(&output, b"original").unwrap();
    for (action, error) in [("pause", "paused"), ("cancel", "canceled")] {
        std::fs::write(&control, action).unwrap();
        assert_eq!(
            download_ftp(
                &format!("ftp://{}/file.bin", listener.local_addr().unwrap()),
                &output,
                &control,
                true,
            ),
            Err(error.into())
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"original");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn validates_data_length_before_writing_and_requires_final_success() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    for (case, size, body, completion, success) in [
        ("exact", Some(8), b"AAAABBBB".to_vec(), Some(226), true),
        (
            "delayed-success",
            Some(8),
            b"AAAABBBB".to_vec(),
            Some(226),
            true,
        ),
        (
            "alternate-success",
            Some(8),
            b"AAAABBBB".to_vec(),
            Some(250),
            true,
        ),
        (
            "overrun",
            Some(8),
            b"AAAABBBBCCCC".to_vec(),
            Some(226),
            false,
        ),
        (
            "late-overrun",
            Some(65536),
            vec![42; 65537],
            Some(226),
            false,
        ),
        ("short", Some(8), b"AAAA".to_vec(), Some(226), false),
        (
            "short-no-completion",
            Some(8),
            b"AAAA".to_vec(),
            None,
            false,
        ),
        ("empty", Some(0), Vec::new(), Some(226), true),
        ("empty-overrun", Some(0), b"A".to_vec(), Some(226), false),
        ("unknown-size", None, b"AAAABBBB".to_vec(), Some(226), true),
        (
            "completion-failure",
            Some(8),
            b"AAAABBBB".to_vec(),
            Some(426),
            false,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server_body = body.clone();
        let (release_tx, release_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut ctrl, _) = listener.accept().unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            ctrl.write_all(b"220 Ready\r\n").unwrap();
            let mut reader = BufReader::new(ctrl.try_clone().unwrap());
            let mut data_listener = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                match line.trim_end() {
                    "USER anonymous" => ctrl.write_all(b"230 Logged in\r\n").unwrap(),
                    "TYPE I" => ctrl.write_all(b"200 Binary\r\n").unwrap(),
                    "SIZE /file.bin" => {
                        if let Some(size) = size {
                            write!(ctrl, "213 {size}\r\n").unwrap();
                        } else {
                            ctrl.write_all(b"502 SIZE unsupported\r\n").unwrap();
                        }
                    }
                    "MDTM /file.bin" => ctrl.write_all(b"213 20261116000000\r\n").unwrap(),
                    "EPSV" => {
                        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                        let port = listener.local_addr().unwrap().port();
                        data_listener = Some(listener);
                        write!(ctrl, "229 Passive (|||{port}|)\r\n").unwrap();
                    }
                    "RETR /file.bin" => {
                        if case == "delayed-success" {
                            // Both waits cross the TCP poll interval without stopping the task.
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        ctrl.write_all(b"150 Opening data\r\n").unwrap();
                        let (mut data, _) = data_listener.take().unwrap().accept().unwrap();
                        if case == "delayed-success" {
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        data.write_all(&server_body).unwrap();
                        drop(data);
                        if let Some(code) = completion {
                            // Oversized responses may already have closed the control socket.
                            let _ = write!(ctrl, "{code} Transfer finished\r\n");
                        } else {
                            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        break;
                    }
                    command => panic!("{case}: unexpected command {command}"),
                }
            }
        });
        let root =
            std::env::temp_dir().join(format!("hls-ftp-length-{}-{case}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.downloading");
        let control = root.join("control");
        std::fs::write(&control, "run").unwrap();
        let worker_output = output.clone();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = download_ftp(
                &format!("ftp://{address}/file.bin"),
                &worker_output,
                &control,
                true,
            );
            result_tx.send(result).unwrap();
        });
        let result = result_rx.recv_timeout(Duration::from_secs(2));
        let _ = release_tx.send(());
        worker.join().unwrap();
        server.join().unwrap();
        let bytes = std::fs::read(&output).unwrap();
        let has_state = output.with_extension("ftp-state.json").exists();
        std::fs::remove_dir_all(root).unwrap();
        let result = result.expect("length errors must not wait for the final reply");
        assert_eq!(result.is_ok(), success, "{case}: {result:?}");
        assert!(
            body.starts_with(&bytes),
            "{case}: output must be a valid prefix"
        );
        if let Some(size) = size {
            assert!(
                bytes.len() as u64 <= size,
                "{case}: no excess bytes may be written"
            );
        }
        if success {
            assert_eq!(result.unwrap(), body.len() as u64, "{case}");
            assert_eq!(bytes, body, "{case}");
            assert!(!has_state, "{case}: success removes resume identity");
        } else {
            let error = result.unwrap_err();
            assert!(
                error.contains(if case == "completion-failure" {
                    "transfer completion rejected"
                } else if case.starts_with("short") {
                    "size mismatch"
                } else {
                    "exceeds declared size"
                }),
                "{case}: {error}"
            );
            assert_eq!(has_state, size.is_some_and(|size| size > 0), "{case}");
        }
    }
}

// ---------------------------------------------------------------------
// Segmented (multi-connection) transfer
// ---------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SegmentServerOptions {
    advertise_rest: bool,
    rest_ok: bool,
    /// Connections beyond this receive `421` at greeting.
    max_connections: usize,
    chunk_delay_ms: u64,
    /// Refuse EPSV/PASV so the client must use active mode (EPRT).
    passive_refused: bool,
}

struct SegmentServer {
    address: std::net::SocketAddr,
    log: std::sync::Arc<std::sync::Mutex<Vec<(usize, String)>>>,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SegmentServer {
    fn commands(&self, prefix: &str) -> Vec<(usize, String)> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, line)| line.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn clear(&self) {
        self.log.lock().unwrap().clear();
    }
}

impl Drop for SegmentServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.address);
    }
}

fn segment_body(len: usize) -> std::sync::Arc<Vec<u8>> {
    std::sync::Arc::new(
        (0..len)
            .map(|index| (index.wrapping_mul(31) ^ (index >> 11)) as u8)
            .collect(),
    )
}

fn spawn_segment_server(
    body: std::sync::Arc<Vec<u8>>,
    options: SegmentServerOptions,
) -> SegmentServer {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let log = std::sync::Arc::clone(&log);
        let connections = std::sync::Arc::clone(&connections);
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut ctrl) = stream else { continue };
                let index = connections.fetch_add(1, Ordering::SeqCst);
                let log = std::sync::Arc::clone(&log);
                let body = std::sync::Arc::clone(&body);
                std::thread::spawn(move || {
                    ctrl.set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    if index >= options.max_connections {
                        let _ = ctrl.write_all(b"421 Too many connections\r\n");
                        return;
                    }
                    ctrl.write_all(b"220 Ready\r\n").unwrap();
                    let mut reader = BufReader::new(ctrl.try_clone().unwrap());
                    let mut data_listener: Option<TcpListener> = None;
                    let mut active_target: Option<std::net::SocketAddr> = None;
                    let mut offset = 0usize;
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let command = line.trim_end().to_string();
                        log.lock().unwrap().push((index, command.clone()));
                        let reply: String = if command == "USER anonymous" {
                            "230 Logged in\r\n".into()
                        } else if command == "TYPE I" {
                            "200 Binary\r\n".into()
                        } else if command == "SIZE /big.bin" {
                            format!("213 {}\r\n", body.len())
                        } else if command == "MDTM /big.bin" {
                            "213 20261115000000\r\n".into()
                        } else if command == "FEAT" {
                            if options.advertise_rest {
                                "211-Features:\r\n SIZE\r\n MDTM\r\n REST STREAM\r\n211 End\r\n"
                                    .into()
                            } else {
                                "211-Features:\r\n SIZE\r\n MDTM\r\n211 End\r\n".into()
                            }
                        } else if command == "EPSV" || command == "PASV" {
                            if options.passive_refused {
                                "502 Passive mode disabled\r\n".into()
                            } else {
                                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                                let port = listener.local_addr().unwrap().port();
                                data_listener = Some(listener);
                                format!("229 Passive (|||{port}|)\r\n")
                            }
                        } else if let Some(spec) = command.strip_prefix("EPRT ") {
                            active_target = Some(parse_test_eprt(spec));
                            "200 EPRT ok\r\n".into()
                        } else if let Some(value) = command.strip_prefix("REST ") {
                            if options.rest_ok {
                                offset = value.parse().unwrap();
                                "350 Restarting\r\n".into()
                            } else {
                                "502 Not implemented\r\n".into()
                            }
                        } else if command == "RETR /big.bin" {
                            ctrl.write_all(b"150 Opening data\r\n").unwrap();
                            let mut data = match active_target.take() {
                                Some(target) => std::net::TcpStream::connect(target).unwrap(),
                                None => data_listener.take().unwrap().accept().unwrap().0,
                            };
                            let mut failed = false;
                            for chunk in body[offset.min(body.len())..].chunks(64 * 1024) {
                                if options.chunk_delay_ms > 0 {
                                    std::thread::sleep(Duration::from_millis(
                                        options.chunk_delay_ms,
                                    ));
                                }
                                if data.write_all(chunk).is_err() {
                                    failed = true;
                                    break;
                                }
                            }
                            drop(data);
                            offset = 0;
                            if failed {
                                "426 Connection closed; transfer aborted\r\n".into()
                            } else {
                                "226 Complete\r\n".into()
                            }
                        } else if command == "NOOP" {
                            "200 OK\r\n".into()
                        } else {
                            "500 Unknown\r\n".into()
                        };
                        if ctrl.write_all(reply.as_bytes()).is_err() {
                            break;
                        }
                    }
                });
            }
        });
    }
    SegmentServer {
        address,
        log,
        connections,
        stop,
    }
}

fn segment_root(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hls-ftp-segmented-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let output = root.join("payload.downloading");
    let control = root.join("control");
    std::fs::write(&control, "run").unwrap();
    (root, output, control)
}

const SEGMENT_TEST_BYTES: usize = 5 * 1024 * 1024 + 4321;

#[test]
fn authenticated_proxy_routes_every_segment_and_refuses_active_mode() {
    use crate::proxy_tunnel::tests::TestProxy;
    for (scheme, passive_refused) in [("http", false), ("socks5h", false), ("http", true)] {
        let body = segment_body(SEGMENT_TEST_BYTES);
        let server = spawn_segment_server(
            body.clone(),
            SegmentServerOptions {
                advertise_rest: true,
                rest_ok: true,
                max_connections: 4,
                chunk_delay_ms: 1,
                passive_refused,
            },
        );
        let proxy = TestProxy::start(scheme);
        let (root, output, control) = segment_root("proxy");
        let port = server.address.port();
        let url = format!("ftp://origin.invalid:{port}/big.bin");
        let result = download_ftp_routed(&url, &output, &control, true, 3, &proxy.url);
        let ports = proxy.ports.lock().unwrap();
        if passive_refused {
            assert!(result.unwrap_err().contains("被动模式"));
            assert!(server.commands("PORT").is_empty() && server.commands("EPRT").is_empty());
            assert_eq!(ports.as_slice(), &[port]);
        } else {
            assert_eq!(result.unwrap(), body.len() as u64);
            assert_eq!(std::fs::read(&output).unwrap(), *body);
            assert!(ports.iter().filter(|p| **p == port).count() > 1);
            assert_eq!(
                ports.iter().filter(|p| **p != port).count(),
                server.commands("EPSV").len()
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Parses `|1|127.0.0.1|4242|` (EPRT argument) in tests.
fn parse_test_eprt(spec: &str) -> std::net::SocketAddr {
    let parts: Vec<&str> = spec.split('|').collect();
    assert_eq!(parts.len(), 5, "EPRT {spec}");
    assert!(parts[1] == "1" || parts[1] == "2", "EPRT {spec}");
    std::net::SocketAddr::new(parts[2].parse().unwrap(), parts[3].parse().unwrap())
}

/// Parses `127,0,0,1,16,146` (PORT argument) in tests.
fn parse_test_port(spec: &str) -> std::net::SocketAddr {
    let parts: Vec<u16> = spec.split(',').map(|part| part.parse().unwrap()).collect();
    assert_eq!(parts.len(), 6, "PORT {spec}");
    let ip = std::net::Ipv4Addr::new(
        parts[0] as u8,
        parts[1] as u8,
        parts[2] as u8,
        parts[3] as u8,
    );
    std::net::SocketAddr::new(ip.into(), parts[4] * 256 + parts[5])
}

#[test]
fn refused_or_unreachable_passive_falls_back_to_active_mode() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    // (case, EPSV reply, PASV reply, EPRT accepted, resume offset)
    for (case, epsv_reply, pasv_reply, eprt_ok, resume) in [
        (
            "eprt",
            "502 Not implemented",
            "502 Not implemented",
            true,
            false,
        ),
        (
            "port",
            "502 Not implemented",
            "425 Passive refused",
            false,
            false,
        ),
        (
            "unreachable-pasv",
            "502 Not implemented",
            "227",
            true,
            false,
        ),
        ("eprt-resume", "425 Cannot open data", "", true, true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut ctrl, _) = listener.accept().unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            ctrl.write_all(b"220 Ready\r\n").unwrap();
            let mut reader = BufReader::new(ctrl.try_clone().unwrap());
            let mut target = None;
            let mut offset = 0usize;
            let mut commands = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let command = line.trim_end().to_string();
                commands.push(command.clone());
                match command.as_str() {
                    "USER anonymous" => ctrl.write_all(b"230 Logged in\r\n").unwrap(),
                    "TYPE I" => ctrl.write_all(b"200 Binary\r\n").unwrap(),
                    "SIZE /file.bin" => ctrl.write_all(b"213 8\r\n").unwrap(),
                    "MDTM /file.bin" => ctrl.write_all(b"213 20261115000000\r\n").unwrap(),
                    "EPSV" => write!(ctrl, "{epsv_reply}\r\n").unwrap(),
                    "PASV" if pasv_reply == "227" => {
                        // Advertise a port nothing listens on.
                        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
                        let port = closed.local_addr().unwrap().port();
                        drop(closed);
                        write!(
                            ctrl,
                            "227 Passive (127,0,0,1,{},{})\r\n",
                            port / 256,
                            port % 256
                        )
                        .unwrap();
                    }
                    "PASV" => write!(ctrl, "{pasv_reply}\r\n").unwrap(),
                    "RETR /file.bin" => {
                        ctrl.write_all(b"150 Opening data\r\n").unwrap();
                        let mut data = std::net::TcpStream::connect(
                            target.take().expect("active address announced"),
                        )
                        .unwrap();
                        data.write_all(&b"AAAABBBB"[offset..]).unwrap();
                        drop(data);
                        ctrl.write_all(b"226 Complete\r\n").unwrap();
                        break;
                    }
                    other => {
                        if let Some(spec) = other.strip_prefix("EPRT ") {
                            if eprt_ok {
                                let addr = parse_test_eprt(spec);
                                assert_eq!(addr.ip(), address.ip(), "{case}: control IP");
                                target = Some(addr);
                                ctrl.write_all(b"200 EPRT ok\r\n").unwrap();
                            } else {
                                ctrl.write_all(b"502 EPRT not implemented\r\n").unwrap();
                            }
                        } else if let Some(spec) = other.strip_prefix("PORT ") {
                            target = Some(parse_test_port(spec));
                            ctrl.write_all(b"200 PORT ok\r\n").unwrap();
                        } else if let Some(value) = other.strip_prefix("REST ") {
                            offset = value.parse().unwrap();
                            ctrl.write_all(b"350 Restarting\r\n").unwrap();
                        } else {
                            panic!("{case}: unexpected command {other}");
                        }
                    }
                }
            }
            commands
        });
        let root =
            std::env::temp_dir().join(format!("hls-ftp-active-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.downloading");
        let control = root.join("control");
        std::fs::write(&control, "run").unwrap();
        if resume {
            std::fs::write(&output, b"AAAA").unwrap();
            let state = ResumeState {
                version: 1,
                host: "127.0.0.1".into(),
                port: address.port(),
                user: "anonymous".into(),
                path: "/file.bin".into(),
                tls: false,
                total: 8,
                modified: "20261115000000".into(),
            };
            std::fs::write(
                output.with_extension("ftp-state.json"),
                serde_json::to_vec(&SingleCheckpoint {
                    resource: state,
                    offset: 4,
                })
                .unwrap(),
            )
            .unwrap();
        }
        let result = download_ftp(
            &format!("ftp://{address}/file.bin"),
            &output,
            &control,
            resume,
        );
        let commands = server.join().unwrap();
        let bytes = std::fs::read(&output).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(result, Ok(8), "{case}: {commands:?}");
        assert_eq!(bytes, b"AAAABBBB", "{case}");
        assert!(
            commands
                .iter()
                .any(|item| item.starts_with("EPRT |1|127.0.0.1|")),
            "{case}"
        );
        assert_eq!(
            commands
                .iter()
                .any(|item| item.starts_with("PORT 127,0,0,1,")),
            !eprt_ok,
            "{case}: {commands:?}"
        );
        if resume {
            // REST still sits directly before RETR in active mode.
            let rest = commands.iter().position(|item| item == "REST 4").unwrap();
            assert_eq!(commands[rest + 1], "RETR /file.bin", "{case}");
        }
    }
}

#[test]
fn segmented_transfer_remembers_active_mode_for_helpers() {
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: true,
            max_connections: 16,
            chunk_delay_ms: 2,
            passive_refused: true,
        },
    );
    let (root, output, control) = segment_root("active");
    let url = format!("ftp://{}/big.bin", server.address);
    let result = download_ftp_with(&url, &output, &control, true, 4);
    let bytes = std::fs::read(&output).unwrap();
    let has_ranges = output.with_extension(SEGMENT_STATE_EXTENSION).exists();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(result.unwrap(), body.len() as u64);
    assert!(
        bytes == *body,
        "segmented active output must equal the remote file"
    );
    assert!(!has_ranges);
    // Passive is probed once by the primary; every later data connection
    // (primary and helpers) goes straight to EPRT.
    let epsv = server.commands("EPSV");
    assert_eq!(epsv, vec![(0, "EPSV".to_string())], "{epsv:?}");
    assert_eq!(
        server.commands("EPRT ").len(),
        server.commands("RETR").len()
    );
    let used: std::collections::BTreeSet<usize> = server
        .commands("RETR")
        .iter()
        .map(|(conn, _)| *conn)
        .collect();
    assert!(
        used.len() >= 2,
        "helpers transferred data in active mode: {used:?}"
    );
}

#[test]
fn segment_planning_skips_done_ranges_and_bounds_segment_size() {
    assert_eq!(
        normalize_segments(vec![(10, 19), (0, 9), (30, 39), (25, 31), (50, 40)]),
        vec![(0, 19), (25, 39)]
    );
    assert_eq!(
        pending_segments(50, &[(0, 19), (25, 39)], 4),
        vec![(20, 23), (24, 24), (40, 43), (44, 47), (48, 49)]
    );
    assert_eq!(pending_segments(10, &[(0, 9)], 4), Vec::<(u64, u64)>::new());
    assert_eq!(segment_length(5 * 1024 * 1024, 4), SEGMENT_MIN_BYTES);
    assert_eq!(segment_length(4 << 30, 2), SEGMENT_MAX_BYTES);
}

#[test]
fn segmented_gating_is_the_same_for_ftp_and_ftps() {
    let size = Some(SEGMENTED_MIN_BYTES);
    assert!(segmented_eligible(4, size, true));
    assert!(segmented_eligible(MAX_FTP_CONNECTIONS + 4, size, true));
    assert!(
        !segmented_eligible(1, size, true),
        "one connection stays single"
    );
    assert!(
        !segmented_eligible(4, Some(SEGMENTED_MIN_BYTES - 1), true),
        "small file"
    );
    assert!(!segmented_eligible(4, None, true), "no SIZE");
    assert!(!segmented_eligible(4, size, false), "no SIZE+MDTM identity");
    // TLS is no longer a gate: an FTPS target with the same facts is eligible.
    let target = parse_ftp_url("ftps://files.example/pub/a.bin").unwrap();
    assert!(target.tls);
    assert!(segmented_eligible(4, size, true));
    // The segmented completion map binds the TLS flag into the identity,
    // so FTP and FTPS checkpoints of the same path never mix.
    let identity = |tls| ResumeState {
        version: 1,
        host: "files.example".into(),
        port: 21,
        user: "anonymous".into(),
        path: "/pub/a.bin".into(),
        tls,
        total: SEGMENTED_MIN_BYTES,
        modified: "20260101000000".into(),
    };
    assert_ne!(identity(true), identity(false));
}

#[test]
fn ftps_data_tls_failure_falls_back_only_before_any_segment_started() {
    let tls = || Err(SegmentError::DataTls("session reuse required".into()));
    // Only a brand-new run with zero recorded ranges may fall back to single-stream.
    assert_eq!(
        segmented_outcome(tls(), &[], false),
        Err(SEGMENTED_FALLBACK.into())
    );
    // When prior resume ranges exist on disk, DataTls must NEVER trigger
    // single-stream File::create fallback or delete `ftp-ranges.json`.
    let resumed_failed = segmented_outcome(tls(), &[(0, 1023)], false).unwrap_err();
    assert_ne!(resumed_failed, SEGMENTED_FALLBACK);
    assert!(resumed_failed.contains("FTPS data TLS failed"));
    // Pause/cancel observed during data TLS handshake must propagate verbatim, never fallback.
    for stop in ["paused", "canceled"] {
        assert_eq!(
            segmented_outcome(Err(SegmentError::DataTls(stop.into())), &[], false),
            Err(stop.into())
        );
        assert_eq!(
            segmented_outcome(Err(SegmentError::DataTls(stop.into())), &[(0, 1023)], false),
            Err(stop.into())
        );
    }
    // After segments succeeded it is an ordinary, resumable failure.
    let failed = segmented_outcome(tls(), &[(0, 1023)], true).unwrap_err();
    assert_ne!(failed, SEGMENTED_FALLBACK);
    assert!(failed.contains("FTPS data TLS failed"));
    // REST handling is unchanged.
    assert_eq!(
        segmented_outcome(Err(SegmentError::RestRejected), &[], false),
        Err(SEGMENTED_FALLBACK.into())
    );
    assert!(
        segmented_outcome(Err(SegmentError::RestRejected), &[(0, 9)], false)
            .unwrap_err()
            .contains("rejected REST")
    );
    assert_eq!(
        segmented_outcome(Err(SegmentError::Failed("paused".into())), &[], true),
        Err("paused".into())
    );
    assert_eq!(segmented_outcome(Ok(()), &[], true), Ok(()));
}

#[cfg(not(windows))]
#[test]
fn ftps_without_schannel_reports_the_platform_instead_of_segmenting() {
    // FTPS uses Windows Schannel; elsewhere the control upgrade fails
    // before SIZE/MDTM, so the segmented path is never entered.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"220 ready\r\n").unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        assert_eq!(line.trim(), "AUTH TLS");
        stream.write_all(b"234 go\r\n").unwrap();
    });
    let dir = std::env::temp_dir().join(format!(
        "hls-ftps-platform-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let control = dir.join("control");
    std::fs::write(&control, "run").unwrap();
    let error = download_ftp_with(
        &format!("ftps://127.0.0.1:{port}/a.bin"),
        &dir.join("a.bin"),
        &control,
        false,
        4,
    )
    .unwrap_err();
    assert!(error.contains("Schannel"), "{error}");
    assert!(!dir.join("a.ftp-ranges.json").exists());
    server.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn fresh_segmented_transfer_ignores_a_matching_checkpoint() {
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: true,
            max_connections: 16,
            chunk_delay_ms: 0,
            passive_refused: false,
        },
    );
    let (root, output, control) = segment_root("fresh");
    std::fs::write(&output, vec![0u8; body.len()]).unwrap();
    write_segment_state(
        &output.with_extension(SEGMENT_STATE_EXTENSION),
        &SegmentState {
            version: 1,
            resource: ResumeState {
                version: 1,
                host: "127.0.0.1".into(),
                port: server.address.port(),
                user: "anonymous".into(),
                path: "/big.bin".into(),
                tls: false,
                total: body.len() as u64,
                modified: "20261115000000".into(),
            },
            done: vec![(0, body.len() as u64 - 1)],
        },
    )
    .unwrap();
    let result = download_ftp_with(
        &format!("ftp://{}/big.bin", server.address),
        &output,
        &control,
        false,
        4,
    );
    let actual = std::fs::read(&output).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result.unwrap(), body.len() as u64);
    assert_eq!(actual.as_slice(), body.as_slice());
    assert!(!server.commands("RETR").is_empty());
}

#[test]
fn segmented_transfer_uses_parallel_rest_connections_and_cleans_up() {
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: true,
            max_connections: 16,
            chunk_delay_ms: 2,
            passive_refused: false,
        },
    );
    let (root, output, control) = segment_root("parallel");
    let url = format!("ftp://{}/big.bin", server.address);
    let result = download_ftp_with(&url, &output, &control, true, 4);
    let bytes = std::fs::read(&output).unwrap();
    let has_ranges = output.with_extension(SEGMENT_STATE_EXTENSION).exists();
    let has_state = output.with_extension("ftp-state.json").exists();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(result.unwrap(), body.len() as u64);
    assert!(
        bytes == *body,
        "segmented output must equal the remote file"
    );
    assert!(!has_ranges && !has_state, "success removes resume state");
    let rests = server.commands("REST ");
    let segments = pending_segments(body.len() as u64, &[], segment_length(body.len() as u64, 4));
    assert_eq!(
        rests.len(),
        segments.len(),
        "one REST per segment: {rests:?}"
    );
    let used: std::collections::BTreeSet<usize> = server
        .commands("RETR")
        .iter()
        .map(|(conn, _)| *conn)
        .collect();
    assert!(
        used.len() >= 2,
        "more than one connection transferred data: {used:?}"
    );
    assert!(server.connections.load(std::sync::atomic::Ordering::SeqCst) <= 4);
}

#[test]
fn single_connection_is_kept_without_rest_stream_or_for_small_files() {
    for (case, advertise_rest, len, connections) in [
        ("no-feat-rest", false, SEGMENT_TEST_BYTES, 4),
        ("small-file", true, 64 * 1024, 4),
        ("one-connection", true, SEGMENT_TEST_BYTES, 1),
    ] {
        let body = segment_body(len);
        let server = spawn_segment_server(
            std::sync::Arc::clone(&body),
            SegmentServerOptions {
                advertise_rest,
                rest_ok: true,
                max_connections: 16,
                chunk_delay_ms: 0,
                passive_refused: false,
            },
        );
        let (root, output, control) = segment_root(case);
        let url = format!("ftp://{}/big.bin", server.address);
        let result = download_ftp_with(&url, &output, &control, true, connections);
        let bytes = std::fs::read(&output).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(result.unwrap(), len as u64, "{case}");
        assert!(bytes == *body, "{case}");
        assert_eq!(
            server.connections.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{case}"
        );
        assert!(server.commands("REST ").is_empty(), "{case}");
        assert_eq!(
            server.commands("FEAT").is_empty(),
            case != "no-feat-rest",
            "{case}"
        );
    }
}

#[test]
fn rejected_rest_falls_back_to_one_fresh_connection() {
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: false,
            max_connections: 16,
            chunk_delay_ms: 0,
            passive_refused: false,
        },
    );
    let (root, output, control) = segment_root("rest-rejected");
    let url = format!("ftp://{}/big.bin", server.address);
    let result = download_ftp_with(&url, &output, &control, true, 4);
    let bytes = std::fs::read(&output).unwrap();
    let has_ranges = output.with_extension(SEGMENT_STATE_EXTENSION).exists();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(result.unwrap(), body.len() as u64);
    assert!(bytes == *body);
    assert!(!has_ranges);
    // Helpers are only opened after the primary's REST succeeded.
    assert_eq!(
        server.connections.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(server.commands("RETR").len(), 1);
}

#[test]
fn refused_helper_connections_leave_the_work_to_the_primary() {
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: true,
            max_connections: 1,
            chunk_delay_ms: 0,
            passive_refused: false,
        },
    );
    let (root, output, control) = segment_root("helpers-refused");
    let url = format!("ftp://{}/big.bin", server.address);
    let result = download_ftp_with(&url, &output, &control, true, 4);
    let bytes = std::fs::read(&output).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(result.unwrap(), body.len() as u64);
    assert!(bytes == *body);
    assert!(server.commands("RETR").iter().all(|(conn, _)| *conn == 0));
}

#[test]
fn paused_segmented_transfer_resumes_only_unrecorded_ranges() {
    use std::sync::atomic::Ordering;
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: true,
            max_connections: 16,
            chunk_delay_ms: 15,
            passive_refused: false,
        },
    );
    let (root, output, control) = segment_root("pause-resume");
    let url = format!("ftp://{}/big.bin", server.address);
    let worker = {
        let (url, output, control) = (url.clone(), output.clone(), control.clone());
        std::thread::spawn(move || download_ftp_with(&url, &output, &control, true, 3))
    };
    // Let every connection write part of a segment, then pause.
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.commands("RETR").len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(250));
    std::fs::write(&control, "pause").unwrap();
    let paused_at = Instant::now();
    let first = worker.join().unwrap();
    assert_eq!(first.unwrap_err(), "paused");
    assert!(paused_at.elapsed() < Duration::from_secs(3));
    let state: SegmentState = serde_json::from_slice(
        &std::fs::read(output.with_extension(SEGMENT_STATE_EXTENSION)).unwrap(),
    )
    .unwrap();
    assert!(
        !state.done.is_empty(),
        "written bytes are recorded on pause"
    );
    assert_eq!(std::fs::metadata(&output).unwrap().len(), body.len() as u64);
    for &(start, end) in &state.done {
        let file = std::fs::read(&output).unwrap();
        assert!(
            file[start as usize..=end as usize] == body[start as usize..=end as usize],
            "recorded range {start}-{end} holds remote bytes"
        );
    }
    server.clear();
    std::fs::write(&control, "run").unwrap();
    let second = download_ftp_with(&url, &output, &control, true, 3);
    let bytes = std::fs::read(&output).unwrap();
    let has_ranges = output.with_extension(SEGMENT_STATE_EXTENSION).exists();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(second.unwrap(), body.len() as u64);
    assert!(bytes == *body);
    assert!(!has_ranges);
    for (_, rest) in server.commands("REST ") {
        let offset: u64 = rest.trim_start_matches("REST ").parse().unwrap();
        assert!(
            !state
                .done
                .iter()
                .any(|(start, end)| *start <= offset && offset <= *end),
            "resume re-requested recorded byte {offset}"
        );
    }
    assert!(server.connections.load(Ordering::SeqCst) >= 2);
}

#[test]
fn changed_remote_identity_discards_the_segment_map() {
    let (root, output, _control) = segment_root("identity");
    let resource = ResumeState {
        version: 1,
        host: "127.0.0.1".into(),
        port: 21,
        user: "anonymous".into(),
        path: "/big.bin".into(),
        tls: false,
        total: 10,
        modified: "20261115000000".into(),
    };
    let path = output.with_extension(SEGMENT_STATE_EXTENSION);
    write_segment_state(
        &path,
        &SegmentState {
            version: 1,
            resource: resource.clone(),
            done: vec![(0, 4)],
        },
    )
    .unwrap();
    let saved: SegmentState = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved.done, vec![(0, 4)]);
    let mut changed = resource.clone();
    changed.modified = "20261116000000".into();
    assert_ne!(saved.resource, changed);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn segmented_resume_preserves_recorded_payload_and_checkpoint_when_rest_or_tls_fails() {
    let body = segment_body(SEGMENT_TEST_BYTES);
    let server = spawn_segment_server(
        std::sync::Arc::clone(&body),
        SegmentServerOptions {
            advertise_rest: true,
            rest_ok: false,
            max_connections: 16,
            chunk_delay_ms: 0,
            passive_refused: false,
        },
    );
    let (root, output, control) = segment_root("preserve-resume-on-failure");
    let saved_prefix_len = 512 * 1024;
    let mut initial = vec![0u8; body.len()];
    initial[..saved_prefix_len].copy_from_slice(&body[..saved_prefix_len]);
    std::fs::write(&output, &initial).unwrap();
    let state_path = output.with_extension(SEGMENT_STATE_EXTENSION);
    let expected_state = SegmentState {
        version: 1,
        resource: ResumeState {
            version: 1,
            host: "127.0.0.1".into(),
            port: server.address.port(),
            user: "anonymous".into(),
            path: "/big.bin".into(),
            tls: false,
            total: body.len() as u64,
            modified: "20261115000000".into(),
        },
        done: vec![(0, saved_prefix_len as u64 - 1)],
    };
    write_segment_state(&state_path, &expected_state).unwrap();

    let err = download_ftp_with(
        &format!("ftp://{}/big.bin", server.address),
        &output,
        &control,
        true,
        4,
    )
    .unwrap_err();
    assert!(err.contains("rejected REST"), "{err}");
    assert!(
        state_path.exists(),
        "existing segmented checkpoint must never be deleted on resume failure"
    );
    let disk_state: SegmentState =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(disk_state.done, vec![(0, saved_prefix_len as u64 - 1)]);
    let disk_bytes = std::fs::read(&output).unwrap();
    assert_eq!(disk_bytes.len(), body.len());
    assert_eq!(
        &disk_bytes[..saved_prefix_len],
        &body[..saved_prefix_len],
        "downloaded prefix must not be truncated by File::create fallback"
    );
    std::fs::remove_dir_all(root).unwrap();
}
