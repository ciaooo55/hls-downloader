//! Lan http.

use super::*;

pub(super) fn parse_http_status_code(header_bytes: &[u8]) -> Result<u16, String> {
    let header_text = String::from_utf8_lossy(header_bytes);
    let status_line = header_text
        .lines()
        .next()
        .ok_or_else(|| "投屏设备响应缺少状态行".to_string())?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err("投屏设备响应格式无效".into());
    }
    parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "投屏设备 HTTP 状态码无效".to_string())
}

pub(super) fn decode_chunked_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut rest = input;
    loop {
        let Some(crlf) = rest.windows(2).position(|pair| pair == b"\r\n") else {
            return Err("投屏设备分块响应不完整".into());
        };
        let size_line =
            std::str::from_utf8(&rest[..crlf]).map_err(|_| "投屏设备分块长度无效".to_string())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(size_hex, 16).map_err(|_| "投屏设备分块长度无效".to_string())?;
        rest = &rest[crlf + 2..];
        if size == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err("投屏设备响应超出大小限制".into());
        }
        if rest.len() < size + 2 || &rest[size..size + 2] != b"\r\n" {
            return Err("投屏设备分块响应截断".into());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

pub(super) fn http_headers(response: &[u8]) -> Result<Option<(usize, &str)>, String> {
    let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Ok(None);
    };
    let headers = std::str::from_utf8(&response[..header_end])
        .map_err(|_| "投屏设备返回了非 UTF-8 响应头".to_string())?;
    Ok(Some((header_end, headers)))
}

pub(super) fn http_transfer_is_chunked(headers: &str) -> Result<bool, String> {
    let mut chunked = false;
    for value in headers.lines().skip(1).filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("transfer-encoding")
            .then_some(value)
    }) {
        for encoding in value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            if !encoding.eq_ignore_ascii_case("chunked") {
                return Err("投屏设备返回了不支持的 Transfer-Encoding".into());
            }
            if chunked {
                return Err("投屏设备返回了无效 Transfer-Encoding".into());
            }
            chunked = true;
        }
    }
    Ok(chunked)
}

pub(super) fn http_chunked_complete_len(body: &[u8]) -> Result<Option<usize>, String> {
    let mut cursor = 0usize;
    loop {
        let Some(line_end_offset) = body[cursor..]
            .windows(2)
            .position(|window| window == b"\r\n")
        else {
            return Ok(None);
        };
        let line_end = cursor + line_end_offset;
        let size_line = std::str::from_utf8(&body[cursor..line_end])
            .map_err(|_| "投屏设备返回了无效 chunked 响应".to_string())?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() {
            return Err("投屏设备返回了无效 chunked 响应".into());
        }
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| "投屏设备返回了无效 chunked 响应".to_string())?;
        cursor = line_end + 2;
        if size == 0 {
            loop {
                let Some(trailer_end_offset) = body[cursor..]
                    .windows(2)
                    .position(|window| window == b"\r\n")
                else {
                    return Ok(None);
                };
                let trailer_end = cursor + trailer_end_offset;
                if trailer_end == cursor {
                    return Ok(Some(trailer_end + 2));
                }
                cursor = trailer_end + 2;
            }
        }
        let chunk_end = cursor
            .checked_add(size)
            .ok_or_else(|| "投屏设备响应过大".to_string())?;
        let framed_end = chunk_end
            .checked_add(2)
            .ok_or_else(|| "投屏设备响应过大".to_string())?;
        if body.len() < framed_end {
            return Ok(None);
        }
        if &body[chunk_end..framed_end] != b"\r\n" {
            return Err("投屏设备返回了无效 chunked 响应".into());
        }
        cursor = framed_end;
    }
}

pub(super) fn lan_http_expected_len(
    raw: &[u8],
    max_body_bytes: usize,
) -> Result<Option<usize>, String> {
    let Some((header_end, headers)) = http_headers(raw)? else {
        return Ok(None);
    };
    let body_start = header_end + 4;
    if http_transfer_is_chunked(headers)? {
        let Some(body_len) = http_chunked_complete_len(&raw[body_start..])? else {
            return Ok(None);
        };
        return body_start
            .checked_add(body_len)
            .map(Some)
            .ok_or_else(|| "投屏设备响应过大".to_string());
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
        .map_err(|_| "投屏设备返回了无效 Content-Length".to_string())?;
    if content_length > max_body_bytes {
        return Err("投屏设备响应过大".into());
    }
    body_start
        .checked_add(content_length)
        .map(Some)
        .ok_or_else(|| "投屏设备响应过大".to_string())
}

pub(super) fn read_lan_http_response(
    stream: &mut TcpStream,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<(u16, String, Vec<u8>), String> {
    let read_limit = max_body_bytes.saturating_add(16 * 1024);
    let deadline = Instant::now() + timeout;
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("读取投屏设备响应超时".into());
        }
        stream.set_read_timeout(Some(remaining)).ok();
        let remaining_cap = read_limit + 1 - raw.len();
        let read_len = chunk.len().min(remaining_cap);
        match stream.read(&mut chunk[..read_len]) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                if let Some(expected_len) = lan_http_expected_len(&raw, max_body_bytes)? {
                    if expected_len > read_limit {
                        return Err("投屏设备响应过大".into());
                    }
                    if raw.len() >= expected_len {
                        raw.truncate(expected_len);
                        break;
                    }
                }
                if raw.len() > read_limit {
                    return Err("投屏设备响应过大".into());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("读取投屏设备响应超时".into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    let Some((header_end, header_text)) = http_headers(&raw)? else {
        return Err("投屏设备响应头不完整".into());
    };
    if let Some(expected_len) = lan_http_expected_len(&raw, max_body_bytes)? {
        if raw.len() < expected_len {
            return Err("投屏设备响应被截断".into());
        }
    }
    let status = parse_http_status_code(&raw[..header_end])?;
    let body_bytes = &raw[header_end + 4..];
    let body = if http_transfer_is_chunked(header_text)? {
        decode_chunked_bounded(body_bytes, max_body_bytes)?
    } else {
        if body_bytes.len() > max_body_bytes {
            return Err("投屏设备响应过大".into());
        }
        body_bytes.to_vec()
    };
    Ok((status, header_text.to_string(), body))
}

pub(super) fn http_get_lan(url: &str, max_bytes: usize) -> Result<(Vec<u8>, String), String> {
    let mut current = url.to_string();
    for hop in 0..=2 {
        let (host, port, path) = split_http_url(&current)?;
        if !is_lan_host(&host) {
            return Err("投屏设备描述地址必须是局域网".into());
        }
        let addr: SocketAddr = format!("{host}:{port}")
            .parse()
            .map_err(|error| format!("cast address: {error}"))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(4))
            .map_err(|error| error.to_string())?;
        stream.set_write_timeout(Some(Duration::from_secs(4))).ok();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|error| error.to_string())?;
        let (status, header_text, body) =
            read_lan_http_response(&mut stream, Duration::from_secs(6), max_bytes)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop >= 2 {
                return Err("投屏设备描述重定向次数过多".into());
            }
            let location = header_text
                .lines()
                .skip(1)
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("location")
                        .then(|| value.trim().to_string())
                })
                .ok_or_else(|| "投屏设备重定向缺少 Location".to_string())?;
            let next = resolve_url(&current, &location);
            if !same_device_host(&current, &next) || !is_lan_url(&next) {
                return Err("投屏设备描述拒绝重定向到非局域网地址".into());
            }
            current = next;
            continue;
        }
        if !(200..=299).contains(&status) {
            return Err(format!("投屏设备描述返回 HTTP {status}"));
        }
        return Ok((body, current));
    }
    Err("投屏设备描述重定向次数过多".into())
}
