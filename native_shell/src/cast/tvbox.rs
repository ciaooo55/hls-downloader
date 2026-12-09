//! Tvbox.

use super::*;

pub(super) fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn push_tvbox(endpoint: &str, media_url: &str, _title: &str) -> Result<(), String> {
    let media_url = media_url.trim();
    if !(media_url.starts_with("http://") || media_url.starts_with("https://")) {
        return Err("待推送的视频地址必须是有效的 HTTP(S) 地址".into());
    }
    let endpoint = endpoint.trim().trim_end_matches('/');
    let action = if endpoint.to_ascii_lowercase().ends_with("/action") {
        endpoint.to_string()
    } else {
        format!("{endpoint}/action")
    };
    let body = format!("do=push&url={}", percent_encode(media_url));
    let mut response = tvbox_http_request("POST", &action, &body, Duration::from_secs(8))?;
    if response.status == 404 || response.status == 405 {
        response = tvbox_http_request(
            "GET",
            &format!("{action}?{body}"),
            "",
            Duration::from_secs(8),
        )?;
    }
    validate_tvbox_response(&response)?;
    Ok(())
}

pub(super) const MAX_TVBOX_HTTP_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub(super) struct TvboxHttpResponse {
    pub(super) status: u16,
    pub(super) body: String,
}

pub(super) fn tvbox_http_decode_chunked_body(body: &[u8]) -> Result<Vec<u8>, String> {
    if http_chunked_complete_len(body)?.is_none() {
        return Err("TVBox 返回了不完整 chunked 响应".into());
    }
    decode_chunked_bounded(body, MAX_TVBOX_HTTP_RESPONSE_BYTES)
}

pub(super) fn tvbox_http_response_expected_len(response: &[u8]) -> Result<Option<usize>, String> {
    let Some((header_end, headers)) = http_headers(response)? else {
        return Ok(None);
    };
    let body_start = header_end + 4;
    if http_transfer_is_chunked(headers)? {
        let Some(body_len) = http_chunked_complete_len(&response[body_start..])? else {
            return Ok(None);
        };
        return body_start
            .checked_add(body_len)
            .map(Some)
            .ok_or_else(|| "TVBox 响应过大".to_string());
    }
    let content_length = headers.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then_some(value.trim())
    });
    let Some(content_length) = content_length else {
        return Ok(None);
    };
    let content_length = content_length
        .parse::<usize>()
        .map_err(|_| "TVBox 返回了无效 Content-Length".to_string())?;
    body_start
        .checked_add(content_length)
        .map(Some)
        .ok_or_else(|| "TVBox 响应过大".to_string())
}

pub(super) fn tvbox_http_request(
    method: &str,
    url: &str,
    body: &str,
    timeout: Duration,
) -> Result<TvboxHttpResponse, String> {
    let (host, port, path) = split_http_url(url)?;
    if !is_lan_host(&host) {
        return Err("TVBox 地址必须是局域网".into());
    }
    let address = SocketAddr::from((
        host.parse::<Ipv4Addr>()
            .map_err(|error| error.to_string())?,
        port,
    ));
    let mut stream = TcpStream::connect_timeout(&address, timeout)
        .map_err(|error| format!("连接 TVBox: {error}"))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let content_headers = if method == "POST" {
        format!(
            "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
            body.len()
        )
    } else {
        String::new()
    };
    let request = format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{content_headers}Connection: close\r\n\r\n{body}");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + timeout;
    let mut response_bytes = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("读取 TVBox 响应超时".into());
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("设置 TVBox 读取超时: {error}"))?;
        let remaining_capacity = MAX_TVBOX_HTTP_RESPONSE_BYTES + 1 - response_bytes.len();
        let read_len = chunk.len().min(remaining_capacity);
        match stream.read(&mut chunk[..read_len]) {
            Ok(0) => break,
            Ok(read) => {
                response_bytes.extend_from_slice(&chunk[..read]);
                if let Some(expected_len) = tvbox_http_response_expected_len(&response_bytes)? {
                    if expected_len > MAX_TVBOX_HTTP_RESPONSE_BYTES {
                        return Err("TVBox 响应过大".into());
                    }
                    if response_bytes.len() >= expected_len {
                        response_bytes.truncate(expected_len);
                        break;
                    }
                }
                if response_bytes.len() > MAX_TVBOX_HTTP_RESPONSE_BYTES {
                    return Err("TVBox 响应过大".into());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("读取 TVBox 响应超时".into());
            }
            Err(error) => return Err(format!("读取 TVBox 响应: {error}")),
        }
    }
    let Some((header_end, headers)) = http_headers(&response_bytes)? else {
        return Err("TVBox 返回了无效响应".into());
    };
    // EOF completes only an unframed response. A shorter Content-Length body
    // must not turn a truncated (possibly empty) receiver reply into success.
    if let Some(expected_len) = tvbox_http_response_expected_len(&response_bytes)? {
        if response_bytes.len() < expected_len {
            return Err("TVBox 返回了不完整 Content-Length 响应".into());
        }
    }
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "TVBox 返回了无效响应".to_string())?;
    let body_start = header_end + 4;
    let body_bytes = if http_transfer_is_chunked(headers)? {
        tvbox_http_decode_chunked_body(&response_bytes[body_start..])?
    } else {
        response_bytes[body_start..].to_vec()
    };
    let body =
        String::from_utf8(body_bytes).map_err(|_| "TVBox 返回了非 UTF-8 响应".to_string())?;
    Ok(TvboxHttpResponse {
        status,
        body: body.trim().to_string(),
    })
}

pub(super) fn validate_tvbox_response(response: &TvboxHttpResponse) -> Result<(), String> {
    if response.status >= 400 {
        return Err(format!("电视拒绝了推送（HTTP {}）", response.status));
    }
    if response.body.is_empty() {
        return Ok(());
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&response.body) {
        let failed_code = value
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|code| code >= 400);
        let failed = value.get("ok") == Some(&serde_json::Value::Bool(false))
            || value.get("success") == Some(&serde_json::Value::Bool(false))
            || value
                .get("error")
                .is_some_and(|item| !item.is_null() && item.as_str() != Some(""))
            || failed_code;
        if failed {
            let message = ["error", "message", "msg"]
                .into_iter()
                .find_map(|key| value.get(key).and_then(serde_json::Value::as_str))
                .filter(|item| !item.trim().is_empty())
                .unwrap_or("电视拒绝了推送");
            return Err(message.to_string());
        }
    }
    let lower = response.body.trim().to_ascii_lowercase();
    if lower.starts_with("error") || lower.starts_with("fail") || lower.starts_with("failed") {
        return Err(response.body.clone());
    }
    Ok(())
}

pub(super) const TVBOX_PORTS: [u16; 4] = [9978, 9979, 9977, 9976];

pub(super) fn tvbox_network_hosts(
    local: Ipv4Addr,
    prefix: u8,
    max_hosts: usize,
) -> VecDeque<Ipv4Addr> {
    let mut hosts = VecDeque::new();
    if max_hosts == 0 || prefix > 30 {
        return hosts;
    }

    let local_u32 = u32::from(local);
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let network = local_u32 & mask;
    let broadcast = network | !mask;
    let mut ranges = Vec::with_capacity(2);
    let mut seen = HashSet::new();

    // A /16 or wider interface can contain tens of thousands of hosts. Keep
    // each interface's own /24 first so round-robin scanning stays local.
    if prefix < 24 {
        let local_24_network = local_u32 & 0xFFFF_FF00;
        let local_24_start = local_24_network
            .saturating_add(1)
            .max(network.saturating_add(1));
        let local_24_end = local_24_network.saturating_add(255).min(broadcast);
        if local_24_start < local_24_end {
            ranges.push((local_24_start, local_24_end));
        }
    }
    ranges.push((network.saturating_add(1), broadcast));

    for (start, end) in ranges {
        for candidate in start..end {
            if hosts.len() >= max_hosts {
                break;
            }
            if candidate == local_u32 {
                continue;
            }
            let host = Ipv4Addr::from(candidate);
            if seen.insert(host) {
                hosts.push_back(host);
            }
        }
        if hosts.len() >= max_hosts {
            break;
        }
    }
    hosts
}

pub(super) fn tvbox_scan_targets(
    networks: &[(Ipv4Addr, u8)],
    max_hosts: usize,
) -> VecDeque<SocketAddr> {
    let mut targets = VecDeque::new();
    if max_hosts == 0 {
        return targets;
    }

    let local_addresses = networks
        .iter()
        .map(|(local, _)| *local)
        .collect::<HashSet<_>>();
    let mut queues = networks
        .iter()
        .map(|&(local, prefix)| tvbox_network_hosts(local, prefix, max_hosts))
        .filter(|queue| !queue.is_empty())
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut remaining_hosts = max_hosts;

    // A bounded scan must not let the first physical adapter consume the whole
    // budget. Take one unique host per adapter per round so Wi-Fi + Ethernet
    // machines still probe every usable LAN before spending deeper budget.
    while remaining_hosts > 0 {
        let mut progressed = false;
        for queue in &mut queues {
            while let Some(host) = queue.pop_front() {
                if local_addresses.contains(&host) || !seen.insert(host) {
                    continue;
                }
                for port in TVBOX_PORTS {
                    targets.push_back(SocketAddr::from((host, port)));
                }
                remaining_hosts -= 1;
                progressed = true;
                break;
            }
            if remaining_hosts == 0 {
                break;
            }
        }
        if !progressed {
            break;
        }
    }
    targets
}

pub(super) fn tvbox_remaining_timeout(deadline: Instant, cap: Duration) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    if remaining.is_zero() {
        None
    } else {
        Some(remaining.min(cap))
    }
}

pub(super) fn discover_tvboxes(timeout: Duration) -> Vec<CastDeviceInfo> {
    if timeout.is_zero() {
        return Vec::new();
    }
    // 走 discovery_scan_networks()：物理网卡地址枚举不到时退回路由探测拿到的本机
    // 地址并假定 /24。以前这里用的是 lan_ipv4_networks()，空表就整个放弃扫描——
    // 一个 TCP 连接都不发，和"TUN 一开就关掉组播兜底"是同一个病根。
    let networks = discovery_scan_networks();
    if networks.is_empty() {
        return Vec::new();
    }
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return Vec::new();
    };
    let targets = tvbox_scan_targets(&networks, 512);
    let queue = Arc::new(Mutex::new(targets));
    let found = Arc::new(Mutex::new(Vec::new()));
    // 单个探测的上限对齐 v5 的 0.45s：电视这类慢设备回一个根页面经常超过 140ms。
    // 之前不敢放宽是因为幻影主机会把这个上限整个吃光；现在非局域网连接在读之前就被
    // 放弃，扫描预算已经花在真实主机上，2500ms 的共享截止仍然由 tvbox_remaining_timeout 把关。
    let probe_cap = timeout.min(Duration::from_millis(450));
    // 只有从本机自己的局域网地址出去的连接才可能真的到达局域网接收端。
    let lan_sources: Arc<Vec<Ipv4Addr>> =
        Arc::new(networks.iter().map(|(item, _)| *item).collect());
    let workers = (0..64)
        .map(|_| {
            let queue = Arc::clone(&queue);
            let found = Arc::clone(&found);
            let lan_sources = Arc::clone(&lan_sources);
            thread::spawn(move || loop {
                if tvbox_remaining_timeout(deadline, probe_cap).is_none() {
                    break;
                }
                let address = queue.lock().ok().and_then(|mut items| items.pop_front());
                let Some(address) = address else { break };
                if let Some(device) = probe_tvbox_until(address, &lan_sources, deadline, probe_cap)
                {
                    if let Ok(mut devices) = found.lock() {
                        devices.push(device);
                    }
                }
            })
        })
        .collect::<Vec<_>>();
    for worker in workers {
        let _ = worker.join();
    }
    Arc::try_unwrap(found)
        .ok()
        .and_then(|items| items.into_inner().ok())
        .unwrap_or_default()
}

pub(super) fn probe_tvbox_until(
    address: SocketAddr,
    lan_sources: &[Ipv4Addr],
    deadline: Instant,
    probe_cap: Duration,
) -> Option<CastDeviceInfo> {
    let connect_timeout = tvbox_remaining_timeout(deadline, probe_cap)?;
    let mut stream = TcpStream::connect_timeout(&address, connect_timeout).ok()?;
    // Clash/Mihomo 之类的 TUN 适配器会替不存在的目标在本地完成 TCP 握手，所以
    // "连上了"根本不能证明对端在局域网上：它可能只是一个幻影主机，甚至可能是隧道
    // 代理返回的页面。只有确认这条连接是从本机自己的某个局域网地址出去的，才继续
    // 当接收端探测；否则立刻放弃，既不浪费扫描预算，也不会误报出一个 TVBox。
    match stream.local_addr().ok()?.ip() {
        IpAddr::V4(local) if lan_sources.contains(&local) => {}
        _ => return None,
    }

    let write_timeout = tvbox_remaining_timeout(deadline, probe_cap)?;
    stream.set_write_timeout(Some(write_timeout)).ok()?;
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        address
    );
    stream.write_all(request.as_bytes()).ok()?;

    let mut body = Vec::with_capacity(1024);
    let mut buffer = [0u8; 1024];
    while body.len() < 8192 {
        let read_timeout = tvbox_remaining_timeout(deadline, probe_cap)?;
        stream.set_read_timeout(Some(read_timeout)).ok()?;
        let want = buffer.len().min(8192 - body.len());
        let count = stream.read(&mut buffer[..want]).ok()?;
        if count == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..count]);
    }

    let text = String::from_utf8_lossy(&body);
    let status = text
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    if status >= 500 {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let matched = ["tvbox", "vod", "player", "/action", "push"]
        .into_iter()
        .any(|marker| lower.contains(marker))
        || text.contains("影视");
    // v5 起就有的一条规则：已知 TVBox 端口上的设备，即使根页面没有返回任何标记也要
    // 报出来。不少分支只回一个空白或极简页面，只靠标记匹配会把它们全部漏掉。
    // 反过来，非 TVBox 端口上的普通 HTTP 服务仍然必须有标记才会被当成接收端。
    if !matched && !TVBOX_PORTS.contains(&address.port()) {
        return None;
    }
    let label = if matched {
        "TVBox / 影视盒子"
    } else {
        "局域网设备"
    };
    let endpoint = format!("http://{address}");
    Some(CastDeviceInfo {
        id: format!("tvbox:{endpoint}"),
        label: label.into(),
        location: endpoint.clone(),
        control_url: endpoint,
        service_type: "tvbox".into(),
    })
}
