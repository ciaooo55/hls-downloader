//! Curl transport.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CurlProxyPlan {
    Direct,
    Arg(String),
    Config(String),
}

pub(super) fn curl_proxy_for_system_lookup(
    lookup: Result<Option<String>, String>,
) -> Option<CurlProxyPlan> {
    match lookup {
        Ok(None) => Some(CurlProxyPlan::Direct),
        Ok(Some(proxy)) => {
            if proxy.chars().any(char::is_control) {
                return None;
            }
            let (scheme, rest) = proxy.split_once("://")?;
            if rest.is_empty() {
                return None;
            }
            match scheme.to_ascii_lowercase().as_str() {
                "http" | "socks4" | "socks4a" | "socks5" | "socks5h" => {
                    Some(CurlProxyPlan::Config(proxy))
                }
                _ => None,
            }
        }
        Err(_) => None,
    }
}

pub(super) fn apply_curl_proxy_args(
    command: &mut std::process::Command,
    plan: &CurlProxyPlan,
) -> Option<String> {
    match plan {
        CurlProxyPlan::Direct => {
            command.arg("--noproxy").arg("*");
            None
        }
        CurlProxyPlan::Arg(proxy) => {
            command.args(["--noproxy", ""]);
            command.arg("-x").arg(proxy);
            None
        }
        CurlProxyPlan::Config(proxy) => {
            command.args(["--noproxy", ""]);
            // Keep authenticated or resolved proxy endpoints out of process listings and curl diagnostics.
            Some(curl_config_line("proxy", proxy))
        }
    }
}

/// One `--config -` line; the value is quoted so curl reads it verbatim.
pub(super) fn curl_config_line(option: &str, value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{option} = \"{escaped}\"\n")
}

pub(super) fn create_curl_temp_dir() -> Result<PathBuf, EngineError> {
    static NEXT_CURL_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = NEXT_CURL_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let candidate = base.join(format!("hls-curl-impersonate-{pid}-{seq}-{nanos}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if fs::create_dir_all(&base).is_err() {
                    return Err(EngineError::Failed("curl-impersonate temp dir".into()));
                }
                match fs::create_dir(&candidate) {
                    Ok(()) => return Ok(candidate),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return Err(EngineError::Failed("curl-impersonate temp dir".into())),
                }
            }
        }
    }
    Err(EngineError::Failed("curl-impersonate temp dir".into()))
}

pub(super) fn fetch_via_curl_impersonate(
    job: &Job,
    range: Option<&str>,
    destinations: &[SocketAddr],
) -> Option<Result<FetchResult, EngineError>> {
    let bundled = curl_exe_for(&job.url);
    let use_profile = bundled.is_some();
    let exe = bundled.or_else(|| {
        if !proxy_needs_curl(&job.proxy) {
            return None;
        }
        #[cfg(windows)]
        let path = {
            use std::os::windows::ffi::OsStringExt;
            use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
            let mut dir = vec![0u16; 32768];
            // SAFETY: `dir` is a valid writable `u16` buffer of `dir.len()` `WCHAR`s, and
            // `dir[..len]` is sliced only when `0 < len < dir.len()`.
            let len = unsafe { GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) } as usize;
            if len == 0 || len >= dir.len() {
                return None;
            }
            PathBuf::from(OsString::from_wide(&dir[..len])).join("curl.exe")
        };
        #[cfg(not(windows))]
        let path = PathBuf::from("/usr/bin/curl");
        path.is_file().then_some(path)
    })?;
    let proxy_plan = match proxy_route(&job.proxy) {
        Ok(ProxyRoute::Direct) => CurlProxyPlan::Direct,
        Ok(ProxyRoute::Manual(proxy)) => {
            if proxy_needs_curl(proxy) {
                if proxy.chars().any(char::is_control) {
                    return Some(Err(EngineError::Failed("代理地址无效".into())));
                }
                CurlProxyPlan::Config(proxy.to_string())
            } else {
                CurlProxyPlan::Arg(proxy.to_string())
            }
        }
        Ok(ProxyRoute::System) => {
            if let Err(error) = check_job_control(job) {
                return Some(Err(error));
            }
            #[cfg(windows)]
            {
                let lookup = lookup_http_system_proxy(&job.url, || {
                    check_job_control(job).map_err(|error| error.to_string())
                });
                if let Err(error) = check_job_control(job) {
                    return Some(Err(error));
                }
                curl_proxy_for_system_lookup(lookup)?
            }
            #[cfg(not(windows))]
            {
                return None;
            }
        }
        Err(error) => return Some(Err(error)),
    };
    let headers = &job.headers;
    let dir = match create_curl_temp_dir() {
        Ok(dir) => dir,
        Err(error) => return Some(Err(error)),
    };
    let result = (|| {
        check_job_control(job)?;
        // 浏览器身份路径每个响应一个 curl 子进程：按任务（控制文件）与全局封顶，
        // 超出上限的连接等待同任务的响应结束（等待期间照常响应暂停/取消）。
        let permit = crate::curl_slots::acquire(
            &job.control,
            crate::curl_slots::per_task_limit(),
            crate::curl_slots::GLOBAL_LIMIT,
            || check_job_control(job),
        )?;
        let header_path = dir.join("headers");
        File::create(&header_path).map_err(|error| EngineError::Failed(error.to_string()))?;
        let mut header_reader = BufReader::new(
            File::open(&header_path).map_err(|error| EngineError::Failed(error.to_string()))?,
        );
        let mut command = std::process::Command::new(exe);
        command
            // Ignore user curlrc: redirects and credential scope belong to Core.
            .arg("--disable")
            .arg("--globoff");
        if let Some(first) = destinations.first() {
            let ips = destinations
                .iter()
                .map(|addr| uri_host(&addr.ip().to_string()))
                .collect::<Vec<_>>()
                .join(",");
            // This process sends one hop. The wildcard also covers curl's IDNA normalization.
            command
                .arg("--resolve")
                .arg(format!("*:{}:{ips}", first.port()));
        }
        if range.is_none() {
            command.arg("--compressed");
        }
        if use_profile {
            command.args(["--impersonate", "chrome146"]);
        }
        command
            .arg("-sS")
            .arg("--connect-timeout")
            .arg("15")
            .args(curl_low_speed_args(
                crate::net_policy::throttle_or_quota_active(),
            ))
            .arg("--dump-header")
            .arg(&header_path)
            .arg("--suppress-connect-headers")
            .arg("--no-buffer")
            .arg("-o")
            .arg(if request_method(job) == "HEAD" {
                if cfg!(windows) {
                    "NUL"
                } else {
                    "/dev/null"
                }
            } else {
                "-"
            });
        command.arg("-A").arg(request_user_agent(headers));
        // Request headers (Cookie, Authorization, ...) go through stdin like the
        // proxy, so they never appear in process listings or audit logs.
        let mut config = String::new();
        for (key, value) in headers {
            if key.eq_ignore_ascii_case("user-agent") || !header_allowed_on_request(key, value) {
                continue;
            }
            config.push_str(&curl_config_line("header", &format!("{key}: {value}")));
        }
        if let Some(range) = range {
            config.push_str(&curl_config_line("header", "Accept-Encoding: identity"));
            config.push_str(&curl_config_line("header", &format!("Range: {range}")));
            let validator = range_validator(job);
            if !validator.is_empty() {
                config.push_str(&curl_config_line(
                    "header",
                    &format!("If-Range: {validator}"),
                ));
            }
        }
        command.args(curl_request_args(job, headers));
        let proxy_config = apply_curl_proxy_args(&mut command, &proxy_plan);
        let quiet_stderr = proxy_config.is_some();
        if let Some(proxy_config) = proxy_config {
            config.push_str(&proxy_config);
        }
        command.args(["--config", "-"]);
        command.arg(&job.url);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let stderr = if quiet_stderr {
            std::process::Stdio::null()
        } else {
            let file = File::create(dir.join("stderr"))
                .map_err(|error| EngineError::Failed(error.to_string()))?;
            std::process::Stdio::from(file)
        };
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|error| EngineError::Failed(error.to_string()))?;
        crate::job_object::assign_child(&child);
        drop(command);
        if let Some(mut child_stdin) = child.stdin.take() {
            if let Err(error) = child_stdin.write_all(config.as_bytes()) {
                if error.kind() != std::io::ErrorKind::BrokenPipe
                    && error.raw_os_error() != Some(232)
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(EngineError::Failed(format!("write curl config: {error}")));
                }
            }
        }
        let mut stdout = child
            .stdout
            .take()
            .expect("curl stdout was configured as piped");
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let reader = match thread::Builder::new()
            .name("curl-response".into())
            .stack_size(256 * 1024)
            .spawn(move || loop {
                let mut buffer = vec![0; 64 * 1024];
                let result = match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        buffer.truncate(count);
                        Ok(buffer)
                    }
                    Err(error) => Err(error),
                };
                let failed = result.is_err();
                if sender.send(result).is_err() || failed {
                    break;
                }
            }) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(EngineError::Failed(error.to_string()));
            }
        };
        let mut body = CurlBody {
            child,
            receiver: Some(receiver),
            reader: Some(reader),
            job: job.clone(),
            dir: dir.clone(),
            buffer: Vec::new(),
            at: 0,
            received: 0,
            limit: None,
            expected: None,
            last_control: Instant::now() - Duration::from_millis(50),
            idle_since: Instant::now(),
            finished: false,
            _permit: permit,
        };
        // curl flushes each dumped header line. Keep headers/trailers separate
        // from stdout, otherwise HTTP trailers become part of the media body.
        // Informational responses cannot supply the final metadata.
        let mut header_bytes = 0;
        let (status, head) = loop {
            let mut head = Vec::new();
            loop {
                let mut byte = [0];
                body.check_control().map_err(|error| {
                    check_job_control(job)
                        .err()
                        .unwrap_or_else(|| EngineError::Failed(error.to_string()))
                })?;
                if header_reader
                    .read(&mut byte)
                    .map_err(|error| EngineError::Failed(error.to_string()))?
                    == 0
                {
                    if let Some(status) = body
                        .child
                        .try_wait()
                        .map_err(|error| EngineError::Failed(error.to_string()))?
                    {
                        // Re-read once after observing child exit so headers flushed right
                        // between the earlier 0-byte read and process termination are not lost.
                        if header_reader
                            .read(&mut byte)
                            .map_err(|error| EngineError::Failed(error.to_string()))?
                            == 0
                        {
                            let error = fs::read_to_string(dir.join("stderr")).unwrap_or_default();
                            return Err(EngineError::Failed(format!(
                                "curl response headers incomplete ({status}): {}",
                                error.trim()
                            )));
                        }
                    } else {
                        if body.idle_since.elapsed() >= CURL_IDLE_TIMEOUT {
                            return Err(EngineError::Failed(
                                "curl response headers stalled".into(),
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                }
                body.idle_since = Instant::now();
                head.push(byte[0]);
                header_bytes += 1;
                if header_bytes > 64 * 1024 {
                    return Err(EngineError::Failed(
                        "curl response headers exceed byte limit".into(),
                    ));
                }
                if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let mut fields = head.lines().next().unwrap_or_default().split_whitespace();
            let protocol = fields.next().unwrap_or_default();
            let status = fields
                .next()
                .and_then(|field| field.parse::<u16>().ok())
                .unwrap_or(0);
            if !protocol.starts_with("HTTP/") || !(100..600).contains(&status) || status == 101 {
                return Err(EngineError::Failed("invalid curl HTTP response".into()));
            }
            if status >= 200 {
                body.idle_since = Instant::now();
                break (status, head);
            }
        };
        let meta = parse_header_meta(&head)?;
        record_download_type(job, status, &head);
        body.limit = job.curl_body_limit;
        // --compressed returns decoded bytes only when range.is_none(), so the
        // wire Content-Length cannot be applied to decoded streams. For range
        // requests we omit --compressed and keep the raw wire length + flag.
        let curl_decoded = range.is_none() && meta.content_encoding;
        let content_length = if curl_decoded {
            None
        } else {
            meta.content_length
        };
        body.expected = if request_method(job) == "HEAD" || matches!(status, 204 | 304) {
            Some(0)
        } else if let Some(length) = content_length {
            Some(length)
        } else if status == 206 {
            parse_content_range(meta.content_range.as_deref().unwrap_or_default())
                .map(|(start, end, _)| {
                    (end - start)
                        .checked_add(1)
                        .ok_or_else(|| EngineError::Failed("Content-Range length overflow".into()))
                })
                .transpose()?
        } else {
            None
        };
        let accept_ranges = meta.accept_ranges || meta.content_range.is_some();
        Ok(FetchResult {
            final_url: job.url.clone(),
            status,
            location: meta.location,
            content_range: meta.content_range,
            content_length,
            content_type: meta.content_type,
            content_encoding: range.is_some() && meta.content_encoding,
            retry_after: meta.retry_after,
            etag: meta.etag,
            last_modified: meta.last_modified,
            accept_ranges,
            body: Body::Curl(Box::new(body)),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    Some(result)
}
