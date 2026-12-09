use super::*;

#[test]
fn ipv6_policy_matches_canonical_address_without_treating_it_as_local_name() {
    assert!(url_allowed(
        "https://[2001:db8::1]/x",
        "[2001:0db8:0:0:0:0:0:1]"
    ));
    assert!(!host_bypassed("2001:db8::1", "<local>"));
    assert!(!url_allowed("magnet:?xt=urn:test", "*"));
}

#[test]
fn saturated_connection_budget_can_stop_without_leaking_a_slot() {
    use std::sync::mpsc;
    let url = "http://budget-stop.invalid/fixture";
    let mut guards: Vec<_> = (0..PER_HOST_CONNECTION_LIMIT)
        .map(|_| acquire(url, || Ok::<(), String>(())).unwrap())
        .collect();
    for action in ["paused", "canceled"] {
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut checks = 0;
            acquire(url, || {
                checks += 1;
                if checks > 1 {
                    // 第二次检查说明确实等过满额预算；检查期间预算锁须已释放。
                    waiting_tx.send(()).unwrap();
                    return Err(stop_rx.recv().unwrap());
                }
                Ok::<(), String>(())
            })
        });
        waiting_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            budget().lock().unwrap().hosts[&host_key(url)],
            PER_HOST_CONNECTION_LIMIT
        );
        stop_tx.send(action.to_string()).unwrap();
        assert!(matches!(worker.join().unwrap(), Err(message) if message == action));
        assert_eq!(
            budget().lock().unwrap().hosts[&host_key(url)],
            PER_HOST_CONNECTION_LIMIT
        );
    }
    guards.pop();
    guards.push(acquire(url, || Ok::<(), String>(())).unwrap());
    drop(guards);
    assert!(!budget().lock().unwrap().hosts.contains_key(&host_key(url)));
}

#[test]
fn overnight_window_wraps_midnight() {
    assert!(in_window_at("22:00", "06:00", 23 * 60));
    assert!(in_window_at("22:00", "06:00", 60));
    assert!(!in_window_at("22:00", "06:00", 12 * 60));
    assert!(!in_window_at("10:00", "10:00", 10 * 60));
    assert_eq!(parse_hhmm("08:30"), Some(8 * 60 + 30));
}

#[test]
fn running_workers_switch_the_shared_global_bucket_at_schedule_boundaries() {
    let mut state = ThrottleState {
        scoped: HashMap::new(),
        hourly: RollingQuota::new(),
        global_schedule: GlobalSchedule {
            global_limit_kib: 2048,
            enabled: true,
            start: "22:00".into(),
            end: "06:00".into(),
            schedule_limit_kib: 128,
        },
    };

    refresh_global_limit_at(&mut state, 21 * 60 + 59);
    assert_eq!(state.scoped["global"].limit_bps, 2048.0 * 1024.0);
    refresh_global_limit_at(&mut state, 22 * 60);
    assert_eq!(state.scoped["global"].limit_bps, 128.0 * 1024.0);
    refresh_global_limit_at(&mut state, 6 * 60);
    assert_eq!(state.scoped["global"].limit_bps, 2048.0 * 1024.0);
    assert_eq!(state.scoped.len(), 1);
}

#[test]
fn task_daily_schedule_crosses_midnight_like_queue_windows() {
    let at = |hhmm: &str| parse_hhmm(hhmm).unwrap();
    // 23:00 -> 06:00：23:30 与 05:59 在窗口内，06:00 与 12:00 不在。
    assert_eq!(
        task_schedule_state("23:00", "06:00", at("23:30"), 0),
        (true, false)
    );
    assert_eq!(
        task_schedule_state("23:00", "06:00", at("05:59"), 0),
        (true, false)
    );
    assert_eq!(
        task_schedule_state("23:00", "06:00", at("06:00"), 0),
        (false, true)
    );
    assert_eq!(
        task_schedule_state("23:00", "06:00", at("12:00"), 0),
        (false, true)
    );
    // 同日窗口。
    assert_eq!(
        task_schedule_state("08:00", "18:00", at("07:59"), 0),
        (false, true)
    );
    assert_eq!(
        task_schedule_state("08:00", "18:00", at("08:00"), 0),
        (true, false)
    );
    // 只有开始：当天到点后允许。
    assert_eq!(
        task_schedule_state("23:00", "", at("22:59"), 0),
        (false, false)
    );
    assert_eq!(
        task_schedule_state("23:00", "", at("23:00"), 0),
        (true, false)
    );
    // 只有停止：只在该分钟触发暂停，09:00 新建的任务当天仍可启动。
    assert_eq!(
        task_schedule_state("", "07:30", at("09:00"), 0),
        (true, false)
    );
    assert_eq!(
        task_schedule_state("", "07:30", at("07:30"), 0),
        (false, true)
    );
    assert_eq!(
        task_schedule_state("", "07:30", at("07:31"), 0),
        (true, false)
    );
}

#[test]
fn local_clock_stays_in_day() {
    assert!(chrono_minutes_now() < 24 * 60);
    let stamp = local_hhmm();
    assert_eq!(stamp.len(), 5);
    assert_eq!(stamp.chars().nth(2), Some(':'));
}

#[test]
fn task_schedule_accepts_daily_and_absolute_times_without_fail_open() {
    assert!(schedule_value_valid("23:59"));
    assert!(schedule_value_valid("2999-01-01T00:00:00Z"));
    assert!(!schedule_value_valid("tomorrow morning"));
    let now = unix_now();
    assert!(!task_schedule_state("2999-01-01T00:00:00Z", "", 0, now).0);
    assert!(task_schedule_state("2000-01-01T00:00:00Z", "", 0, now).0);
    assert!(!task_schedule_state("invalid", "", 0, now).0);
    assert_eq!(task_schedule_state("", "invalid", 0, now), (false, true));
    assert_eq!(
        parse_rfc3339_epoch("2026-08-23T08:00:00+08:00"),
        parse_rfc3339_epoch("2026-08-23T00:00:00Z")
    );
    assert!(parse_rfc3339_epoch("2026-02-29T00:00:00Z").is_none());
    assert!(parse_rfc3339_epoch("2024-02-29T00:00:00Z").is_some());
}

#[test]
fn throttle_unlimited_does_not_sleep() {
    let started = Instant::now();
    consume(1024 * 1024, || -> Result<(), ()> {
        panic!("unlimited transfer must not poll control")
    })
    .unwrap();
    assert!(started.elapsed() < Duration::from_millis(50));
}

#[test]
fn throttle_wait_can_stop_and_recheck_live_configuration() {
    let scope = "fixture:interruptible-wait";
    configure_scoped_limit(scope, 1);
    assert_eq!(
        consume_bucket(scope, 64 * 1024, &mut || Err("paused")),
        Err("paused")
    );
    consume_bucket(scope, 64 * 1024, &mut || {
        // 同步回调可取得限速锁，且解除限速后不再等待剩余字节。
        configure_scoped_limit(scope, 0);
        Ok::<(), ()>(())
    })
    .unwrap();
    clear_scoped_limit(scope);
}

#[test]
fn scoped_throttle_shares_queue_bucket_and_separates_tasks() {
    let first = ThrottleContext {
        global_limit_kib: 4096,
        schedule_enabled: false,
        schedule_start: String::new(),
        schedule_end: String::new(),
        schedule_limit_kib: 0,
        hourly_quota_mib: 0,
        queue_id: "media".into(),
        queue_limit_kib: 1024,
        task_id: "one".into(),
        task_limit_kib: 512,
        control: PathBuf::new(),
    };
    let second = ThrottleContext {
        task_id: "two".into(),
        task_limit_kib: 256,
        ..first.clone()
    };
    configure_throttle_context(&first);
    configure_throttle_context(&second);
    let state = throttle().lock().unwrap_or_else(|error| error.into_inner());
    assert_eq!(state.scoped["global"].limit_bps, 4096.0 * 1024.0);
    assert_eq!(state.scoped["queue:media"].limit_bps, 1024.0 * 1024.0);
    assert_eq!(state.scoped["task:one"].limit_bps, 512.0 * 1024.0);
    assert_eq!(state.scoped["task:two"].limit_bps, 256.0 * 1024.0);
    drop(state);
    with_throttle_context(Some(first.clone()), || {
        assert_eq!(current_throttle_context(), Some(first));
    });
    assert!(current_throttle_context().is_none());
    clear_scoped_limit("task:one");
    clear_scoped_limit("task:two");
}

#[test]
fn scoped_queue_bucket_enforces_aggregate_bytes_across_workers() {
    // Queue configuration tests intentionally prune `queue:*` scopes and
    // run in parallel with this timing test. Use a private fixture scope so
    // that cleanup cannot turn this bucket into an unlimited one midway.
    let scope = "fixture:aggregate-workers";
    configure_scoped_limit(scope, 512);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let started = Instant::now();
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                consume_bucket(scope, 32 * 1024, &mut || Ok::<(), ()>(())).unwrap();
            })
        })
        .collect();
    barrier.wait();
    for worker in workers {
        worker.join().unwrap();
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(90),
        "64 KiB escaped the shared 512 KiB/s queue bucket in {elapsed:?}"
    );
    clear_scoped_limit(scope);
}

#[test]
fn queue_limit_sync_removes_deleted_profiles() {
    sync_queue_limits([("default", 0), ("temporary", 64)]);
    sync_queue_limits([("default", 128)]);
    let state = throttle().lock().unwrap_or_else(|error| error.into_inner());
    assert!(state.scoped.contains_key("queue:default"));
    assert!(!state.scoped.contains_key("queue:temporary"));
    assert_eq!(state.scoped["queue:default"].limit_bps, 128.0 * 1024.0);
}

#[test]
fn rolling_hourly_quota_releases_only_expired_bytes() {
    let start = Instant::now();
    let window = Duration::from_secs(60);
    let mut quota = RollingQuota::new();
    quota.limit_bytes = 100;

    assert_eq!(quota.reserve(start, 70, window).0, 70);
    assert_eq!(
        quota.reserve(start + Duration::from_secs(30), 50, window).0,
        30
    );
    let (reserved, wait) = quota.reserve(start + Duration::from_secs(59), 1, window);
    assert_eq!(reserved, 0);
    assert!(wait <= Duration::from_secs(1));

    assert_eq!(
        quota.reserve(start + Duration::from_secs(60), 70, window).0,
        70
    );
    assert_eq!(quota.used_bytes, 100);
    assert!(quota.samples.len() <= 2);
}

#[test]
fn weekday_and_proxy_bypass() {
    assert!(weekday_allowed_at("", 3));
    assert!(weekday_allowed_at("1,2,3,4,5,6,7", 7));
    assert!(!weekday_allowed_at("1,2,3,4,5", 6));
    assert!(weekday_allowed_at("6,7", 7));
    assert!(host_bypassed("intranet", "<local>"));
    assert!(host_bypassed("cdn.example.test", "example.test"));
    assert!(!host_bypassed("cdn.example.test", "other.test"));
    assert_eq!(
        effective_proxy("direct", "http://127.0.0.1:9", "", "https://cdn.test/a", ""),
        DIRECT_PROXY_SENTINEL
    );
    for url in [
        "https://cdn.test/a",
        "https://cdn.test:8443/a",
        "https://user:secret@cdn.test/a",
    ] {
        assert_eq!(
            effective_proxy("manual", "http://127.0.0.1:9", "cdn.test", url, ""),
            DIRECT_PROXY_SENTINEL
        );
    }
    assert_eq!(
        effective_proxy("manual", "http://127.0.0.1:9", "", "https://cdn.test/a", ""),
        "http://127.0.0.1:9"
    );
    assert_eq!(
        effective_proxy("system", "http://127.0.0.1:9", "", "https://cdn.test/a", ""),
        SYSTEM_PROXY_SENTINEL
    );
    assert_eq!(
        effective_proxy(
            "direct",
            "http://127.0.0.1:9",
            "",
            "https://cdn.test/a",
            SYSTEM_PROXY_SENTINEL,
        ),
        SYSTEM_PROXY_SENTINEL
    );
    assert_eq!(
        effective_proxy(
            "direct",
            "http://127.0.0.1:9",
            "",
            "https://cdn.test/a",
            "http://127.0.0.1:7777",
        ),
        "http://127.0.0.1:7777"
    );
}

#[test]
fn allowed_hosts_support_exact_and_subdomain_patterns() {
    assert!(url_allowed("https://media.example.test/a.mp4", ""));
    assert!(url_allowed(
        "https://media.example.test/a.mp4",
        "media.example.test"
    ));
    assert!(url_allowed(
        "https://cdn.example.test/a.mp4",
        "*.example.test"
    ));
    assert!(!url_allowed(
        "https://example.invalid/a.mp4",
        "*.example.test,media.test"
    ));
    assert!(url_allowed("http://127.0.0.1:8765/a", "127.0.0.1"));
    assert!(url_allowed("http://10.12.4.8/a", "10.0.0.0/8"));
    assert!(!url_allowed("http://11.12.4.8/a", "10.0.0.0/8"));
    assert!(url_allowed("https://[2001:db8::3]/a", "2001:db8::/32"));
    assert!(url_allowed(
        "https://media12.example.test/a",
        "media*.example.test"
    ));
    assert!(url_allowed(
        "https://cdn.example.test:8443/a",
        "cdn.example.test:8443"
    ));
    assert!(!url_allowed(
        "https://cdn.example.test/a",
        "cdn.example.test:8443"
    ));
}

#[test]
fn throttle_fast_path_skips_mutex_when_unlimited_and_transitions_when_limited() {
    let unlimited = ThrottleContext {
        queue_id: "default".into(),
        task_id: "fast-path-task".into(),
        ..ThrottleContext::default()
    };
    // Hold the global THROTTLE mutex while resetting hints to 0: if `consume`
    // tried to acquire the mutex on the unlimited fast path, it would deadlock.
    {
        let mut state = throttle().lock().unwrap_or_else(|e| e.into_inner());
        let saved_schedule = std::mem::take(&mut state.global_schedule);
        let saved_hourly = state.hourly.limit_bytes;
        let saved_limits: Vec<(String, f64)> = state
            .scoped
            .iter()
            .map(|(k, b)| (k.clone(), b.limit_bps))
            .collect();
        state.hourly.limit_bytes = 0;
        for bucket in state.scoped.values_mut() {
            bucket.limit_bps = 0.0;
        }
        update_throttle_hints(&state);
        assert_eq!(ACTIVE_THROTTLE_HINTS.load(Ordering::Acquire), 0);

        with_throttle_context(Some(unlimited.clone()), || {
            consume(256 * 1024, || -> Result<(), &'static str> {
                panic!("fast path must not invoke control check")
            })
            .unwrap();
        });

        // Restore prior global state for any concurrent tests.
        state.global_schedule = saved_schedule;
        state.hourly.limit_bytes = saved_hourly;
        for (scope, limit_bps) in saved_limits {
            if let Some(bucket) = state.scoped.get_mut(&scope) {
                bucket.limit_bps = limit_bps;
            }
        }
        update_throttle_hints(&state);
    }

    // Transition into throttled mode for a private task scope and verify it enforces the limit.
    let scope = "task:fast-path-transition";
    let throttled_ctx = ThrottleContext {
        queue_id: "default".into(),
        task_id: "fast-path-transition".into(),
        ..ThrottleContext::default()
    };
    configure_scoped_limit(scope, 1);
    assert_ne!(ACTIVE_THROTTLE_HINTS.load(Ordering::Acquire) & HINT_TASK, 0);
    with_throttle_context(Some(throttled_ctx), || {
        assert_eq!(consume(64 * 1024, || Err("throttled")), Err("throttled"));
    });
    clear_scoped_limit(scope);
}

#[test]
fn effective_global_speed_limit_respects_enabled_toggle() {
    assert_eq!(effective_global_speed_limit_kib(2048, true), 2048);
    assert_eq!(effective_global_speed_limit_kib(2048, false), 0);
    assert_eq!(effective_global_speed_limit_kib(0, true), 0);
    assert_eq!(effective_global_speed_limit_kib(0, false), 0);
}

#[test]
fn throttle_or_quota_active_reflects_context_and_scoped_limits() {
    let task_id = "curl-low-speed-check-task";
    let scope = format!("task:{task_id}");
    let ctx_with_task_limit = ThrottleContext {
        task_id: task_id.into(),
        task_limit_kib: 64,
        ..ThrottleContext::default()
    };
    with_throttle_context(Some(ctx_with_task_limit), || {
        assert!(throttle_or_quota_active());
    });

    let ctx_with_hourly = ThrottleContext {
        task_id: task_id.into(),
        hourly_quota_mib: 100,
        ..ThrottleContext::default()
    };
    with_throttle_context(Some(ctx_with_hourly), || {
        assert!(throttle_or_quota_active());
    });

    let ctx_dynamic = ThrottleContext {
        task_id: task_id.into(),
        ..ThrottleContext::default()
    };
    configure_scoped_limit(&scope, 32);
    with_throttle_context(Some(ctx_dynamic), || {
        assert!(throttle_or_quota_active());
    });
    clear_scoped_limit(&scope);
}

#[test]
fn parse_url_authority_handles_scheme_specific_delimiters_and_ipv6() {
    let ftp = parse_url_authority("ftp://alice:p?ss#1@Files.Example.Test.:2121/pub/a.bin")
        .expect("ftp authority");
    assert_eq!(ftp.scheme, "ftp");
    assert_eq!(ftp.userinfo, Some("alice:p?ss#1"));
    assert_eq!(ftp.host, "files.example.test");
    assert_eq!(ftp.port, Some(2121));
    assert!(url_allowed(
        "ftp://alice:p?ss#1@files.example.test:2121/pub/a.bin",
        "files.example.test:2121"
    ));
    assert!(!url_allowed(
        "ftp://alice:p?ss#1@files.example.test:2121/pub/a.bin",
        "alice"
    ));

    let sftp_v6 = parse_url_authority("sftp://bob:sec#ret?x@[2001:DB8::1]:2222?ignored=1#frag")
        .expect("sftp ipv6 authority");
    assert_eq!(sftp_v6.host, "2001:db8::1");
    assert!(sftp_v6.ipv6);
    assert_eq!(sftp_v6.port, Some(2222));
    assert_eq!(sftp_v6.bracketed_host(), "[2001:db8::1]");
    assert_eq!(sftp_v6.hostport(), "[2001:db8::1]:2222");

    // HTTP/HTTPS/WS/WSS split authority at ['/', '?', '#'] BEFORE '@', so '@evil' in query cannot spoof host.
    let http = parse_url_authority("https://real.example.test/path?redirect=https://@spoof.test")
        .expect("http authority");
    assert_eq!(http.host, "real.example.test");
    let http_q =
        parse_url_authority("https://real.example.test?@spoof.test").expect("http query authority");
    assert_eq!(http_q.host, "real.example.test");

    for invalid in [
        "",
        "magnet:?xt=urn:btih:123",
        "https:///missing-host",
        "ftp://user@/missing-host",
        "http://[bad-ipv6]/a",
        "http://host:0/a",
        "http://host:99999/a",
        "https://evil\0host.test/a",
    ] {
        assert!(parse_url_authority(invalid).is_none(), "{invalid}");
    }
}

#[test]
fn manual_proxy_without_url_returns_fail_closed_sentinel_even_when_bypassed() {
    assert!(proxy_route_sentinel(INVALID_MANUAL_PROXY));
    assert_eq!(
        effective_proxy("manual", "", "", "https://cdn.test/a", ""),
        INVALID_MANUAL_PROXY
    );
    assert_eq!(
        effective_proxy("MANUAL", "   ", "cdn.test,*", "https://cdn.test/a", ""),
        INVALID_MANUAL_PROXY
    );
    // Explicit per-task proxy is still honored in manual mode (and subject to bypass).
    assert_eq!(
        effective_proxy(
            "manual",
            "",
            "",
            "https://cdn.test/a",
            "http://127.0.0.1:7890"
        ),
        "http://127.0.0.1:7890"
    );
    assert_eq!(
        effective_proxy(
            "manual",
            "",
            "cdn.test",
            "https://cdn.test/a",
            "http://127.0.0.1:7890"
        ),
        DIRECT_PROXY_SENTINEL
    );
}

#[test]
fn parse_url_authority_trims_unicode_whitespace_cr_lf_and_bom() {
    for wrapped in [
        "\u{00a0}https://Media.Example.Test:8443/path?x=1\u{00a0}",
        "\u{3000}https://Media.Example.Test:8443/path?x=1\u{3000}",
        "\r\n\t https://Media.Example.Test:8443/path?x=1 \r\n",
        "\u{feff}https://Media.Example.Test:8443/path?x=1",
        " \u{feff}\u{3000}https://Media.Example.Test:8443/path?x=1 ",
    ] {
        let auth = parse_url_authority(wrapped).expect(wrapped);
        assert_eq!(auth.scheme, "https");
        assert_eq!(auth.host, "media.example.test");
        assert_eq!(auth.port, Some(8443));
        assert_eq!(url_host(wrapped), "media.example.test");
        assert_eq!(host_key(wrapped), "media.example.test:8443");
        assert!(!url_allowed(wrapped, "other.example.test"));
        assert!(url_allowed(wrapped, "media.example.test:8443"));
        assert_eq!(
            effective_proxy(
                "manual",
                "http://127.0.0.1:7890",
                "*.example.test",
                wrapped,
                "",
            ),
            DIRECT_PROXY_SENTINEL
        );
    }

    // Interior control characters must still fail closed.
    assert!(parse_url_authority("https://media.example.test/pa\nth").is_none());
    assert!(parse_url_authority("https://media.example\r.test/path").is_none());
}

#[test]
fn host_and_url_bypass_support_wildcards_cidrs_ports_and_trailing_dots() {
    // `*` wildcard and `*.domain` / trailing-dot normalization
    assert!(host_bypassed("anything.example.com", "*"));
    assert!(host_bypassed("api.example.com", "*.example.com"));
    assert!(host_bypassed("api.example.com.", "*.example.com."));
    assert!(host_bypassed("example.com.", ".example.com."));
    assert!(!host_bypassed("example.com", "*.example.com"));

    // IPv4 and IPv6 CIDR blocks + non-matching numeric domain suffixes
    assert!(host_bypassed("10.24.0.9", "10.0.0.0/8, 192.168.0.0/16"));
    assert!(host_bypassed("192.168.12.34", "10.0.0.0/8;192.168.0.0/16"));
    assert!(!host_bypassed("172.16.0.1", "10.0.0.0/8, 192.168.0.0/16"));
    assert!(host_bypassed("fd12:3456::1", "fd00::/8"));
    assert!(host_bypassed("[fd12:3456::1]", "fd00::/8"));
    assert!(!host_bypassed("2001:db8::1", "fd00::/8"));
    assert!(!host_bypassed("127.0.0.1", "0.1"));

    // Port-qualified IPv4, IPv6, and domain bypass entries + default scheme ports
    assert!(host_bypassed("[::1]:8080", "[::1]:8080"));
    assert!(!host_bypassed("[::1]:8081", "[::1]:8080"));
    assert!(!host_bypassed("[::1]", "[::1]:8080"));
    assert!(host_bypassed("127.0.0.1:8080", "127.0.0.1:8080"));
    assert!(!host_bypassed("127.0.0.1:9090", "127.0.0.1:8080"));

    assert_eq!(
        effective_proxy(
            "manual",
            "http://127.0.0.1:7890",
            "[::1]:8080, 127.0.0.1:8080, internal.example.com.:443",
            "http://[0:0:0:0:0:0:0:1]:8080/video.mp4",
            "",
        ),
        DIRECT_PROXY_SENTINEL
    );
    assert_eq!(
        effective_proxy(
            "manual",
            "http://127.0.0.1:7890",
            "[::1]:8080",
            "http://[::1]:8081/video.mp4",
            "",
        ),
        "http://127.0.0.1:7890"
    );
    assert_eq!(
        effective_proxy(
            "manual",
            "http://127.0.0.1:7890",
            "internal.example.com.:443",
            "https://internal.example.com/secure.bin",
            "",
        ),
        DIRECT_PROXY_SENTINEL
    );
    assert_eq!(
        effective_proxy(
            "manual",
            "http://127.0.0.1:7890",
            "internal.example.com:443",
            "http://internal.example.com/plain.bin",
            "",
        ),
        "http://127.0.0.1:7890"
    );
}
