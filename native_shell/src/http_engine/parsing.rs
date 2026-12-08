//! Parsing.

use super::*;

pub(super) struct ParsedUrl {
    pub(super) https: bool,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) path: String,
}

pub(super) fn is_wire_header_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

pub(super) fn header_is_wire_safe(key: &str, value: &str) -> bool {
    !key.is_empty()
        && key.bytes().all(is_wire_header_tchar)
        && !value.chars().any(|ch| ch.is_control() && ch != '\t')
}

pub(super) fn header_forbidden_on_wire(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "connection"
            | "range"
            | "if-range"
            | "accept-encoding"
            | "transfer-encoding"
            | "te"
            | "upgrade"
            | "trailer"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authorization"
    )
}

pub(super) fn header_allowed_on_request(key: &str, value: &str) -> bool {
    if MEDIA_CANCELED.with(|slot| slot.borrow().is_some())
        && matches!(
            key.to_ascii_lowercase().as_str(),
            "if-none-match" | "if-modified-since" | "if-match" | "if-unmodified-since"
        )
    {
        return false;
    }
    header_is_wire_safe(key, value) && !header_forbidden_on_wire(key)
}

pub(super) fn header_token_ok(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(char::is_control)
}

pub use hls_client::request_validation::{
    http_fetch_url_allowed, remote_resource_url_allowed, sanitize_http_method,
};

pub(super) fn parse_http_url(raw: &str) -> Result<ParsedUrl, EngineError> {
    let raw = raw.trim();
    if !http_fetch_url_allowed(raw) {
        return Err(EngineError::Failed("url must be http(s)".into()));
    }
    let lower = raw.to_ascii_lowercase();
    let (https, prefix_len) = if lower.starts_with("https://") {
        (true, "https://".len())
    } else if lower.starts_with("http://") {
        (false, "http://".len())
    } else {
        return Err(EngineError::Failed("invalid URL scheme".into()));
    };
    let rest = raw[prefix_len..]
        .split_once('#')
        .map(|(head, _)| head)
        .unwrap_or(&raw[prefix_len..]);
    let authority_end = [rest.find('/'), rest.find('?')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    let (hostport, request_target) = rest.split_at(authority_end);
    // Socket hostnames are bare; HTTP authorities/WinHTTP retain brackets.
    // Canonicalize literals so equivalent IPv6 spellings share an origin.
    let (host, port) = if let Some(literal) = hostport.strip_prefix('[') {
        let (address, suffix) = literal
            .split_once(']')
            .ok_or_else(|| EngineError::Failed("invalid IPv6 host".into()))?;
        let host = ipv6_host(
            address
                .parse::<Ipv6Addr>()
                .map_err(|_| EngineError::Failed("invalid IPv6 host".into()))?,
        );
        let port = if suffix.is_empty() {
            None
        } else {
            Some(
                suffix
                    .strip_prefix(':')
                    .ok_or_else(|| EngineError::Failed("invalid IPv6 authority".into()))?,
            )
        };
        (host, port)
    } else if let Some((host, port)) = hostport.rsplit_once(':') {
        if host.contains([':', '[', ']']) {
            return Err(EngineError::Failed("invalid url host".into()));
        }
        (host.to_string(), Some(port))
    } else {
        if hostport.contains(['[', ']']) {
            return Err(EngineError::Failed("invalid url host".into()));
        }
        (hostport.to_string(), None)
    };
    let port = match port {
        Some(port) if !port.is_empty() && port.bytes().all(|ch| ch.is_ascii_digit()) => port
            .parse::<u16>()
            .map_err(|_| EngineError::Failed("invalid port".into()))?,
        Some(_) => return Err(EngineError::Failed("invalid port".into())),
        None => {
            if https {
                443
            } else {
                80
            }
        }
    };
    if host.is_empty()
        || host
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || matches!(ch, '/' | '\\' | '\0' | '#' | '?' | '@'))
    {
        return Err(EngineError::Failed("url host missing".into()));
    }
    if request_target
        .chars()
        .any(|ch| ch.is_ascii_control() || ch == ' ')
    {
        return Err(EngineError::Failed("url path invalid".into()));
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path: if request_target.starts_with('?') {
            format!("/{request_target}")
        } else if request_target.is_empty() {
            "/".into()
        } else {
            request_target.into()
        },
    })
}

pub(super) fn host_header(parsed: &ParsedUrl) -> String {
    let default_port = if parsed.https { 443 } else { 80 };
    if parsed.port == default_port {
        uri_host(&parsed.host)
    } else {
        format!("{}:{}", uri_host(&parsed.host), parsed.port)
    }
}

pub(super) fn uri_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub(crate) fn ipv6_host(address: Ipv6Addr) -> String {
    // Browser URL origins serialize mapped addresses as hexadecimal pieces.
    if address.to_ipv4_mapped().is_some() {
        let segments = address.segments();
        format!("::ffff:{:x}:{:x}", segments[6], segments[7])
    } else {
        address.to_string()
    }
}

pub(super) fn header_value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (key, value) = line.split_once(':')?;
    if key.trim().eq_ignore_ascii_case(name) {
        Some(value.trim())
    } else {
        None
    }
}

pub(super) fn record_download_type(job: &Job, status: u16, headers: &str) {
    if !matches!(status, 200 | 206) || job.output.as_os_str().is_empty() {
        return;
    }
    let value = |name| {
        headers
            .lines()
            .filter_map(|line| header_value(line, name))
            .next_back()
            .unwrap_or("")
    };
    let metadata = serde_json::json!({
        "content_type": value("Content-Type"),
        "content_disposition": value("Content-Disposition"),
    });
    let _ = fs::write(
        job.progress.with_extension("response.json"),
        metadata.to_string(),
    );
}

#[derive(Default)]
pub(super) struct HeaderMeta {
    pub(super) location: Option<String>,
    pub(super) content_length: Option<u64>,
    pub(super) content_type: String,
    pub(super) content_range: Option<String>,
    pub(super) retry_after: Option<Duration>,
    pub(super) etag: String,
    pub(super) last_modified: String,
    pub(super) accept_ranges: bool,
    pub(super) chunked: bool,
    pub(super) content_encoding: bool,
}

pub(super) fn parse_header_meta(head: &str) -> Result<HeaderMeta, EngineError> {
    let mut meta = HeaderMeta::default();
    for line in head.lines() {
        if let Some(value) = header_value(line, "Location") {
            meta.location = Some(value.to_string());
        }
        if let Some(value) = header_value(line, "Content-Length") {
            for field in value.split(',') {
                let length = http_decimal(field.trim())
                    .ok_or_else(|| EngineError::Failed("invalid Content-Length".into()))?;
                if meta
                    .content_length
                    .is_some_and(|previous| previous != length)
                {
                    return Err(EngineError::Failed("conflicting Content-Length".into()));
                }
                meta.content_length = Some(length);
            }
        }
        if let Some(value) = header_value(line, "Content-Type") {
            meta.content_type = value.to_string();
        }
        if let Some(value) = header_value(line, "Content-Range") {
            if meta.content_range.replace(value.to_string()).is_some() {
                return Err(EngineError::Failed("multiple Content-Range fields".into()));
            }
        }
        if let Some(value) = header_value(line, "ETag") {
            if !meta.etag.is_empty() && value != meta.etag {
                return Err(EngineError::Failed("conflicting ETag".into()));
            }
            meta.etag = value.to_string();
        }
        if let Some(value) = header_value(line, "Last-Modified") {
            if !meta.last_modified.is_empty() && value != meta.last_modified {
                return Err(EngineError::Failed("conflicting Last-Modified".into()));
            }
            meta.last_modified = value.to_string();
        }
        if let Some(value) = header_value(line, "Retry-After") {
            // 支持 delta-seconds；无效值保留现有本地退避，不猜测日期格式。
            meta.retry_after = value.parse::<u64>().ok().map(Duration::from_secs);
        }
        if let Some(value) = header_value(line, "Accept-Ranges") {
            meta.accept_ranges = value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("bytes"));
        }
        if let Some(value) = header_value(line, "Transfer-Encoding") {
            if meta.chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(EngineError::Failed("unsupported Transfer-Encoding".into()));
            }
            meta.chunked = true;
        }
        if let Some(value) = header_value(line, "Content-Encoding") {
            // `identity` and an empty value describe the unchanged entity.
            meta.content_encoding |=
                !value.trim().is_empty() && !value.trim().eq_ignore_ascii_case("identity");
        }
    }
    if meta.chunked && meta.content_length.is_some() {
        return Err(EngineError::Failed(
            "conflicting HTTP response framing".into(),
        ));
    }
    Ok(meta)
}

pub(super) fn http_decimal(value: &str) -> Option<u64> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(super) fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let mut text = value.trim();
    if text
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bytes"))
    {
        text = text[5..].strip_prefix(' ')?.trim_start();
    }
    let (range, total_text) = text.split_once('/')?;
    let (start_text, end_text) = range.split_once('-')?;
    let start = http_decimal(start_text.trim())?;
    let end = http_decimal(end_text.trim())?;
    let total_text = total_text.trim();
    let total = if total_text == "*" {
        None
    } else {
        Some(http_decimal(total_text)?)
    };
    if end < start {
        return None;
    }
    if let Some(total) = total {
        if total == 0 || end >= total {
            return None;
        }
    }
    Some((start, end, total))
}

pub(super) fn require_content_range_start(
    header: Option<&str>,
    expected_start: u64,
) -> Result<(), EngineError> {
    match parse_content_range(header.unwrap_or("")) {
        Some((start, _, _)) if start == expected_start => Ok(()),
        Some((start, _, _)) => Err(EngineError::RangeUnsupported(format!(
            "Content-Range start {start} != {expected_start}"
        ))),
        None => Err(EngineError::RangeUnsupported(
            "Range response missing valid Content-Range".into(),
        )),
    }
}

pub(super) fn require_content_range_total(
    header: Option<&str>,
    expected_total: u64,
) -> Result<(), EngineError> {
    if expected_total == 0 {
        return Ok(());
    }
    match parse_content_range(header.unwrap_or("")) {
        Some((_, _, Some(total))) if total == expected_total => Ok(()),
        Some((_, _, Some(total))) => Err(EngineError::RangeUnsupported(format!(
            "Content-Range total {total} != {expected_total}"
        ))),
        Some((_, _, None)) => Err(EngineError::RangeUnsupported(
            "Content-Range total missing".into(),
        )),
        None => Err(EngineError::RangeUnsupported(
            "Range response missing valid Content-Range".into(),
        )),
    }
}

pub(super) fn require_response_identity(
    job: &Job,
    response: &FetchResult,
) -> Result<(), EngineError> {
    let etag = strong_etag(&job.etag);
    let (field, expected, received) = if header_token_ok(&etag) {
        ("ETag", etag.as_str(), response.etag.trim())
    } else {
        (
            "Last-Modified",
            job.last_modified.trim(),
            response.last_modified.trim(),
        )
    };
    // If-Range 响应可省略表示元数据，但不能用明确冲突的身份拼接已保存的字节。
    if header_token_ok(expected) && !received.is_empty() && received != expected {
        return Err(EngineError::RangeUnsupported(format!(
            "resource identity changed: {field} differs from the saved download"
        )));
    }
    Ok(())
}

pub(super) fn full_entity_length(response: &FetchResult) -> Result<Option<u64>, EngineError> {
    if response.content_encoding {
        return Err(EngineError::Failed("unexpected Content-Encoding".into()));
    }
    if response.status == 206 {
        let range = response
            .content_range
            .as_deref()
            .and_then(parse_content_range);
        if let Some((0, end, Some(total))) = range {
            if end + 1 == total && response.content_length.is_none_or(|len| len == total) {
                return Ok(Some(total));
            }
        }
        return Err(EngineError::RangeUnsupported(
            "incomplete full entity Content-Range".into(),
        ));
    }
    Ok(response.content_length)
}

pub(super) fn request_method(job: &Job) -> &'static str {
    let method = job.method.trim();
    if method.eq_ignore_ascii_case("POST") {
        "POST"
    } else if method.eq_ignore_ascii_case("HEAD") {
        "HEAD"
    } else {
        "GET"
    }
}

pub(super) fn post_body(job: &Job) -> Result<Vec<u8>, EngineError> {
    if !request_method(job).eq_ignore_ascii_case("POST") || job.body_path.as_os_str().is_empty() {
        return Ok(Vec::new());
    }
    fs::read(&job.body_path).map_err(|err| EngineError::Failed(err.to_string()))
}

pub(super) fn curl_request_args(job: &Job, headers: &HashMap<String, String>) -> Vec<OsString> {
    let mut args = Vec::new();
    match request_method(job) {
        "POST" => {
            args.push(OsString::from("--request"));
            args.push(OsString::from("POST"));
            args.push(OsString::from("--data-binary"));
            if job.body_path.as_os_str().is_empty() {
                args.push(OsString::new());
            } else {
                let mut body = OsString::from("@");
                body.push(&job.body_path);
                args.push(body);
            }
            // --data-binary otherwise invents application/x-www-form-urlencoded.
            // Preserve native/raw semantics when the caller did not set a type.
            if !headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("content-type"))
            {
                args.push(OsString::from("-H"));
                args.push(OsString::from("Content-Type:"));
            }
        }
        "HEAD" => {
            // `-X HEAD` does not give curl HEAD response semantics; --head does.
            args.push(OsString::from("--head"));
        }
        _ => {}
    }
    args
}

pub(super) fn range_validator(job: &Job) -> String {
    let etag = strong_etag(&job.etag);
    if header_token_ok(&etag) {
        return etag;
    }
    let modified = job.last_modified.trim().to_string();
    if header_token_ok(&modified) {
        modified
    } else {
        String::new()
    }
}

pub(super) fn resolve_location(current: &ParsedUrl, location: &str) -> String {
    let location = location.trim();
    if location.is_empty()
        || location.contains('\r')
        || location.contains('\n')
        || location.contains('\0')
    {
        return String::new();
    }
    let scheme = if current.https { "https" } else { "http" };
    let lower = location.to_ascii_lowercase();
    if current.https && lower.starts_with("http://") {
        return String::new();
    }
    let target = if lower.starts_with("http://") || lower.starts_with("https://") {
        location.to_string()
    } else if has_absolute_scheme(location) {
        return String::new();
    } else if let Some(rest) = location.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else {
        let origin = format!("{scheme}://{}", host_header(current));
        let base_path = current.path.split('?').next().unwrap_or("/");
        if location.starts_with('/') {
            format!("{origin}{location}")
        } else if location.starts_with('?') {
            format!("{origin}{base_path}{location}")
        } else if location.starts_with('#') {
            format!("{origin}{}{location}", current.path)
        } else {
            let dir = base_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
            format!("{origin}{dir}/{location}")
        }
    };
    // RFC 3986: only the path participates in dot-segment removal. Preserve
    // authority, query bytes and percent escapes for signed request identities.
    let Some(scheme_sep) = target.find("://") else {
        return String::new();
    };
    let authority_start = scheme_sep + 3;
    let path_start = target[authority_start..]
        .find(['/', '?', '#'])
        .map(|index| authority_start + index)
        .unwrap_or(target.len());
    let path_end = target[path_start..]
        .find(['?', '#'])
        .map(|index| path_start + index)
        .unwrap_or(target.len());
    format!(
        "{}{}{}",
        &target[..path_start],
        crate::harvest::normalize_url_path(&target[path_start..path_end]),
        &target[path_end..]
    )
}

pub(crate) fn has_absolute_scheme(reference: &str) -> bool {
    let bytes = reference.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    let mut index = 1;
    while index < bytes.len()
        && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'+' | b'.' | b'-'))
    {
        index += 1;
    }
    bytes.get(index) == Some(&b':')
}
