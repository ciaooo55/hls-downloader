//! Tcp transport.

use super::*;

pub(super) fn http_get(
    job: &Job,
    parsed: &ParsedUrl,
    range: Option<&str>,
    destinations: &[SocketAddr],
) -> Result<FetchResult, EngineError> {
    let mut stream = match proxy_route(&job.proxy)? {
        ProxyRoute::Direct if !destinations.is_empty() => {
            TcpStream::connect(destinations).map_err(|e| EngineError::Failed(e.to_string()))?
        }
        ProxyRoute::Direct => TcpStream::connect((parsed.host.as_str(), parsed.port))
            .map_err(|err| EngineError::Failed(err.to_string()))?,
        ProxyRoute::System | ProxyRoute::Manual(_) => {
            return Err(EngineError::Failed("http proxy uses WinHTTP".into()));
        }
    };
    stream
        .set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|err| EngineError::Failed(err.to_string()))?;
    let mut header = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept-Encoding: identity\r\nUser-Agent: {}\r\n",
        request_method(job),
        parsed.path,
        host_header(parsed),
        request_user_agent(&job.headers)
    );
    if let Some(range) = range {
        header.push_str(&format!("Range: {range}\r\n"));
        let validator = range_validator(job);
        if !validator.is_empty() {
            header.push_str(&format!("If-Range: {validator}\r\n"));
        }
    }
    for (key, value) in &job.headers {
        if key.eq_ignore_ascii_case("user-agent") || !header_allowed_on_request(key, value) {
            continue;
        }
        header.push_str(&format!("{key}: {value}\r\n"));
    }
    let body = post_body(job)?;
    if !body.is_empty() {
        header.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    header.push_str("\r\n");
    stream
        .write_all(header.as_bytes())
        .map_err(|err| EngineError::Failed(err.to_string()))?;
    if !body.is_empty() {
        stream
            .write_all(&body)
            .map_err(|err| EngineError::Failed(err.to_string()))?;
    }
    // 短超时只用于轮询暂停/取消；持续慢网仍沿用 60 秒无数据超时。
    // 包住响应头和实体底层，使 chunked 的大小行和 trailer 等待也能停止。
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|err| EngineError::Failed(err.to_string()))?;
    let mut stream = InterruptibleTcpStream {
        stream,
        control: job.control.clone(),
        last_control: Instant::now() - Duration::from_millis(50),
        range_stop: job.range_stop.clone(),
        outer_stop: current_range_outer_stop(),
    };
    let mut buf = Vec::with_capacity(4096);
    let mut block = [0u8; 4096];
    let mut header_start = 0;
    let mut scan_from = 0;
    let (split, status) = loop {
        if let Some(offset) = buf[scan_from..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            let split = scan_from + offset;
            let head = String::from_utf8_lossy(&buf[header_start..split]);
            let mut fields = head
                .lines()
                .next()
                .unwrap_or_default()
                .split_ascii_whitespace();
            let version = fields.next();
            let status = fields
                .next()
                .filter(|code| code.len() == 3)
                .and_then(http_decimal)
                .filter(|code| (100..600).contains(code) && *code != 101)
                .ok_or_else(|| EngineError::Failed("invalid HTTP status".into()))?
                as u16;
            if !matches!(version, Some("HTTP/1.0" | "HTTP/1.1")) {
                return Err(EngineError::Failed("invalid HTTP version".into()));
            }
            if status < 200 {
                // Interim responses have no body; the final headers may already
                // share this read. Keep one cumulative cap for the entire chain.
                header_start = split + 4;
                scan_from = header_start;
                continue;
            }
            break (split, status);
        }
        if buf.len() == 64 * 1024 {
            return Err(EngineError::Failed("response headers truncated".into()));
        }
        let want = block.len().min(64 * 1024 - buf.len());
        let count = match stream.read(&mut block[..want]) {
            Ok(count) => count,
            Err(err) => {
                check_job_control(job)?;
                return Err(EngineError::Failed(err.to_string()));
            }
        };
        if count == 0 {
            return Err(EngineError::Failed("response headers truncated".into()));
        }
        // 只检查新增字节及跨块边界；同次读取的正文由 Body::Tcp 的 prefix 保留。
        scan_from = buf.len().saturating_sub(3).max(header_start);
        buf.extend_from_slice(&block[..count]);
    };
    let head = String::from_utf8_lossy(&buf[header_start..split]);
    let leftover = buf[split + 4..].to_vec();
    let meta = parse_header_meta(&head)?;
    record_download_type(job, status, &head);
    let no_body = request_method(job) == "HEAD" || matches!(status, 204 | 304);
    let accept_ranges = meta.accept_ranges || meta.content_range.is_some();
    let body = Body::Tcp {
        prefix: leftover,
        at: 0,
        stream,
        remaining: if no_body {
            Some(0)
        } else {
            meta.content_length
        },
    };
    let body = if meta.chunked && !no_body {
        Body::Chunked(ChunkedReader::new(Box::new(body)))
    } else {
        body
    };
    Ok(FetchResult {
        final_url: job.url.clone(),
        status,
        location: meta.location,
        content_range: meta.content_range,
        content_length: meta.content_length,
        content_type: meta.content_type,
        content_encoding: meta.content_encoding,
        retry_after: meta.retry_after,
        etag: meta.etag,
        last_modified: meta.last_modified,
        accept_ranges,
        body,
    })
}
