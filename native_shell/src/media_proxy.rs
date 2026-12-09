//! Credential-aware LAN playback. Only URLs registered by a fetched manifest
//! are addressable; browser credentials never enter the advertised URLs.

use crate::TaskSpec;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAX_ROUTES: usize = 8192;
const MAX_ROUTE_BYTES: usize = 4 * 1024 * 1024;
const MAX_REFERENCES: usize = 4096;

#[derive(Default)]
struct Routes {
    by_id: HashMap<u64, (String, bool, u64)>,
    by_url: HashMap<(String, bool), u64>,
    access: BTreeMap<u64, u64>,
    clock: u64,
    next_id: u64,
    bytes: usize,
}

impl Routes {
    fn touch(&mut self, id: u64) {
        let (_, _, previous) = self.by_id.get_mut(&id).expect("registered route");
        self.access.remove(previous);
        self.clock += 1;
        *previous = self.clock;
        self.access.insert(self.clock, id);
    }

    fn register(&mut self, url: String, is_template: bool) -> u64 {
        let key = (url.clone(), is_template);
        if let Some(&id) = self.by_url.get(&key) {
            self.touch(id);
            return id;
        }
        while self.by_id.len() >= MAX_ROUTES || self.bytes + url.len() > MAX_ROUTE_BYTES {
            if let Some((_, id)) = self.access.pop_first() {
                if let Some((evicted_url, evicted_template, _)) = self.by_id.remove(&id) {
                    self.bytes -= evicted_url.len();
                    self.by_url.remove(&(evicted_url, evicted_template));
                }
            }
        }
        self.next_id += 1;
        self.bytes += url.len();
        let id = self.next_id;
        self.by_url.insert((url.clone(), is_template), id);
        self.by_id.insert(id, (url, is_template, 0));
        self.touch(id);
        id
    }

    fn get(&mut self, id: u64) -> Option<(String, bool)> {
        let (url, is_template, _) = self.by_id.get(&id)?;
        let result = (url.clone(), *is_template);
        self.touch(id);
        Some(result)
    }
}

fn is_always_forbidden_media_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        std::net::IpAddr::V6(v6) => v6.to_ipv4().map_or_else(
            || v6.is_unicast_link_local() || v6.is_unspecified() || v6.is_multicast(),
            |v4| is_always_forbidden_media_ip(std::net::IpAddr::V4(v4)),
        ),
    }
}

fn is_loopback_media_host(host: &str) -> bool {
    let trimmed = host.trim_end_matches('.').trim_matches(['[', ']']);
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost")
}

pub(crate) struct MediaProxy {
    spec: TaskSpec,
    replay: String,
    network_scope: crate::http_engine::NetworkScope,
    network_policy: Option<crate::net_policy::NetworkPolicyContext>,
    root_is_loopback: bool,
    pub canceled: Arc<AtomicBool>,
    routes: Mutex<Routes>,
}

impl MediaProxy {
    pub fn new(spec: TaskSpec, replay: String) -> Result<Self, String> {
        if !spec.request_method.is_empty() && !spec.request_method.eq_ignore_ascii_case("GET") {
            return Err("此媒体使用非 GET 请求，请先下载后投屏".into());
        }
        if !crate::http_engine::http_fetch_url_allowed(&spec.url)
            || crate::http_engine::http_origin(&spec.url).is_none()
        {
            return Err("媒体地址无效".into());
        }
        let (root_host, _) = crate::net_policy::url_host_port(&spec.url);
        if root_host.is_empty()
            || root_host
                .parse::<std::net::IpAddr>()
                .is_ok_and(is_always_forbidden_media_ip)
        {
            return Err("媒体地址无效".into());
        }
        let root_is_loopback = is_loopback_media_host(&root_host);
        let network_policy = crate::net_policy::current_network_policy();
        let network_scope = {
            let _clear = crate::http_engine::set_media_network_scope(None);
            crate::http_engine::entry_network_scope(&spec.url, &spec.proxy)
        };
        Ok(Self {
            replay: crate::credentials::bind_replay_source_url(&replay, &spec.url),
            spec,
            network_scope,
            network_policy,
            root_is_loopback,
            canceled: Arc::new(AtomicBool::new(false)),
            routes: Mutex::new(Routes::default()),
        })
    }

    fn public_only(&self) -> bool {
        matches!(self.network_scope, crate::http_engine::NetworkScope::Public)
    }

    fn validate_sub_url(&self, url: &str) -> Result<(), String> {
        if url.len() > 16 * 1024
            || !crate::http_engine::http_fetch_url_allowed(url)
            || crate::http_engine::http_origin(url).is_none()
        {
            return Err("清单包含无效媒体地址".into());
        }
        if let Some(policy) = &self.network_policy {
            if !crate::net_policy::url_allowed(url, &policy.allowed_hosts) {
                return Err("清单地址不在允许的域名范围内".into());
            }
        }
        if !self.spec.origin_boundary.is_empty()
            && crate::http_engine::http_origin(url).as_deref()
                != Some(self.spec.origin_boundary.as_str())
        {
            return Err("清单地址超出允许的源站范围".into());
        }
        crate::http_engine::validate_media_target(self.public_only(), url)?;
        let (host, _) = crate::net_policy::url_host_port(url);
        if host.is_empty() {
            return Err("清单包含无效媒体地址".into());
        }
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            if is_always_forbidden_media_ip(ip) {
                return Err("清单不能引用链路本地或未指定地址".into());
            }
        }
        if !self.root_is_loopback && is_loopback_media_host(&host) {
            return Err("非本机回环媒体源不能引用本机回环地址".into());
        }
        Ok(())
    }

    pub fn cast_name(&self) -> &str {
        match manifest_kind(&self.spec.url, &self.spec.mime_type, b"") {
            Some("hls") => "index.m3u8",
            Some("dash") => "index.mpd",
            _ => {
                let path = self
                    .spec
                    .url
                    .split(['?', '#'])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match self.spec.mime_type.split(';').next().unwrap_or("").trim() {
                    "video/webm" => "media.webm",
                    "video/x-matroska" => "media.mkv",
                    "audio/mpeg" => "media.mp3",
                    "audio/mp4" => "media.m4a",
                    "audio/aac" => "media.aac",
                    _ if path.ends_with(".webm") => "media.webm",
                    _ if path.ends_with(".mkv") => "media.mkv",
                    _ if path.ends_with(".mp3") => "media.mp3",
                    _ if path.ends_with(".m4a") => "media.m4a",
                    _ if path.ends_with(".aac") => "media.aac",
                    _ => "media.mp4",
                }
            }
        }
    }

    fn route_literal(&self, prefix: &str, url: String) -> Result<String, String> {
        self.validate_sub_url(&url)?;
        let id = self
            .routes
            .lock()
            .map_err(|_| "media routes poisoned")?
            .register(url, false);
        Ok(format!("{prefix}/r/{id}"))
    }

    fn route_template(&self, prefix: &str, url: String) -> Result<String, String> {
        let (host, _) = crate::net_policy::url_host_port(&url);
        if host.contains('$') {
            return Err("清单包含无效媒体地址".into());
        }
        self.validate_sub_url(&url)?;
        let variables = template_variables(&url)?;
        let id = self
            .routes
            .lock()
            .map_err(|_| "media routes poisoned")?
            .register(url, true);
        let mut local = format!("{prefix}/r/{id}");
        for name in variables {
            local.push_str(&format!("/${name}$"));
        }
        Ok(local)
    }

    fn source(&self, sub: &str) -> Result<String, String> {
        if sub.is_empty() || sub == self.cast_name() {
            return Ok(self.spec.url.clone());
        }
        let mut parts = sub.split('/');
        if parts.next() != Some("r") {
            return Err("media route not found".into());
        }
        let id = parts
            .next()
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or("media route not found")?;
        let (url, is_template) = self
            .routes
            .lock()
            .map_err(|_| "media routes poisoned")?
            .get(id)
            .ok_or("media route not found")?;
        let args: Vec<&str> = parts.collect();
        if !is_template {
            if !args.is_empty() {
                return Err("media route not found".into());
            }
            return Ok(url);
        }
        instantiate_template(&url, &args)
    }

    pub fn serve(
        &self,
        stream: TcpStream,
        request: &str,
        sub: &str,
        prefix: &str,
    ) -> Result<(), String> {
        let method = request
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().next())
            .unwrap_or("");
        if !matches!(method, "GET" | "HEAD") {
            return status(&stream, 405);
        }
        if self.canceled.load(Ordering::Relaxed) {
            return status(&stream, 404);
        }
        let Ok(url) = self.source(sub) else {
            return status(&stream, 404);
        };
        let kind = manifest_kind(
            &url,
            if url == self.spec.url {
                &self.spec.mime_type
            } else {
                ""
            },
            b"",
        );
        let query = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|target| target.split_once('?'))
            .map(|(_, query)| query)
            .unwrap_or("");
        let Some(request_url) = hls_reload_url(&url, query, kind == Some("hls")) else {
            return status(&stream, 400);
        };
        if !crate::http_engine::http_fetch_url_allowed(&request_url) {
            return status(&stream, 400);
        }
        if (url != self.spec.url || request_url != self.spec.url)
            && (self.validate_sub_url(&url).is_err()
                || self.validate_sub_url(&request_url).is_err())
        {
            return status(&stream, 403);
        }
        let range = request
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("range"))
            .map(|(_, value)| value.trim());
        if range.is_some_and(|value| {
            value.len() > 256
                || !value.starts_with("bytes=")
                || !value[6..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b',' | b' '))
        }) {
            return status(&stream, 416);
        }
        let mut spec = self.spec.clone();
        if crate::http_engine::http_origin(&self.spec.url) != crate::http_engine::http_origin(&url)
        {
            spec.headers
                .retain(|name, _| !crate::credentials::sensitive_header_name(name));
        }
        spec.url = url;
        let range = if kind.is_some() { None } else { range };
        // Share the accepted socket without creating an inheritable Windows handle.
        let peer = Arc::new(stream);
        let mut stream = peer.as_ref();
        let mut started = false;
        let _network =
            crate::http_engine::set_media_network_scope(Some(self.network_scope.clone()));
        let result = crate::net_policy::with_network_policy(self.network_policy.clone(), || {
            crate::http_engine::with_media_response(
                &spec,
                &self.replay,
                &request_url,
                method,
                range,
                &self.canceled,
                Arc::clone(&peer),
                |mut response| {
                    if !(200..300).contains(&response.status) {
                        started = true;
                        return status(
                            stream,
                            if (400..600).contains(&response.status) {
                                response.status
                            } else {
                                502
                            },
                        );
                    }
                    let mut first = Vec::new();
                    if method != "HEAD" {
                        (&mut response)
                            .take(4096)
                            .read_to_end(&mut first)
                            .map_err(|e| e.to_string())?;
                    }
                    let kind = manifest_kind(&response.final_url, &response.content_type, &first);
                    if let Some(kind) = kind {
                        if method == "HEAD" {
                            started = true;
                            return write_head(stream, 200, mime(kind), None, None, false);
                        }
                        if response.status != 200 {
                            return Err("清单未返回完整正文".into());
                        }
                        let limit = crate::media::MAX_MANIFEST_BYTES;
                        if response.content_length.is_some_and(|n| n > limit) {
                            return Err("投屏清单超过读取上限".into());
                        }
                        (&mut response)
                            .take(limit + 1 - first.len() as u64)
                            .read_to_end(&mut first)
                            .map_err(|e| e.to_string())?;
                        if first.len() as u64 > limit {
                            return Err("投屏清单超过读取上限".into());
                        }
                        if response
                            .content_length
                            .is_some_and(|n| n != first.len() as u64)
                        {
                            return Err("投屏清单正文不完整".into());
                        }
                        let text = std::str::from_utf8(&first).map_err(|_| "投屏清单不是 UTF-8")?;
                        let mut route_bytes = 0;
                        let mut register = |url: String, is_template: bool| {
                            route_bytes += url.len();
                            if route_bytes > MAX_ROUTE_BYTES / 2 {
                                return Err("投屏清单地址总长度超限".into());
                            }
                            if is_template {
                                self.route_template(prefix, url)
                            } else {
                                self.route_literal(prefix, url)
                            }
                        };
                        let rewritten = if kind == "hls" {
                            rewrite_hls(text, &response.final_url, |url| register(url, false))?
                        } else {
                            rewrite_dash(text, &response.final_url, &mut register)?
                        };
                        started = true;
                        write_head(
                            stream,
                            200,
                            mime(kind),
                            Some(rewritten.len() as u64),
                            None,
                            false,
                        )?;
                        return stream
                            .write_all(rewritten.as_bytes())
                            .map_err(|e| e.to_string());
                    }
                    started = true;
                    write_head(
                        stream,
                        response.status,
                        &response.content_type,
                        response.content_length,
                        response.content_range.as_deref(),
                        response.accept_ranges,
                    )?;
                    if method == "HEAD" {
                        return Ok(());
                    }
                    stream.write_all(&first).map_err(|e| e.to_string())?;
                    let mut buffer = [0u8; 64 * 1024];
                    loop {
                        let n = response.read(&mut buffer).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        stream.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
                    }
                    Ok(())
                },
            )
        });
        if result.is_err() && !started {
            return status(stream, 502);
        }
        result
    }
}

fn hls_reload_url(source: &str, query: &str, known_hls: bool) -> Option<String> {
    let mut directives = BTreeMap::new();
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let valid = match name {
            "_HLS_msn" | "_HLS_part" => {
                !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
                    && value.parse::<u64>().is_ok()
            }
            "_HLS_skip" => matches!(value, "YES" | "v2"),
            _ => continue,
        };
        if !valid || directives.insert(name, value).is_some() {
            return None;
        }
    }
    if directives.contains_key("_HLS_part") && !directives.contains_key("_HLS_msn") {
        return None;
    }
    if directives.is_empty() && !known_hls {
        return Some(source.into());
    }
    let (raw, fragment) = source
        .split_once('#')
        .map_or((source, None), |(raw, tail)| (raw, Some(tail)));
    let (base, existing) = raw.split_once('?').unwrap_or((raw, ""));
    let is_directive = |pair: &str| {
        matches!(
            pair.split('=').next().unwrap_or(""),
            "_HLS_msn" | "_HLS_part" | "_HLS_skip"
        )
    };
    if directives.is_empty() && !existing.split('&').any(is_directive) {
        return Some(source.into());
    }
    // Keep signed query bytes and their order; only replace delivery directives.
    // A receiver cannot override source tokens, hosts or arbitrary parameters.
    let mut pairs: Vec<_> = if existing.is_empty() {
        Vec::new()
    } else {
        existing
            .split('&')
            .filter(|pair| !is_directive(pair))
            .map(str::to_string)
            .collect()
    };
    pairs.extend(
        directives
            .into_iter()
            .map(|(name, value)| format!("{name}={value}")),
    );
    let mut url = base.to_string();
    if !pairs.is_empty() {
        url.push('?');
        url.push_str(&pairs.join("&"));
    }
    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }
    Some(url)
}

fn status(stream: &TcpStream, code: u16) -> Result<(), String> {
    write_head(stream, code, "text/plain", Some(0), None, false)
}

fn write_head(
    mut stream: &TcpStream,
    code: u16,
    content_type: &str,
    length: Option<u64>,
    range: Option<&str>,
    ranges: bool,
) -> Result<(), String> {
    let content_type = if content_type.is_empty() || content_type.chars().any(char::is_control) {
        "application/octet-stream"
    } else {
        content_type
    };
    let mut head = format!("HTTP/1.1 {code} Media\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Type: {content_type}\r\n");
    if let Some(length) = length {
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    if let Some(range) = range.filter(|v| !v.chars().any(char::is_control)) {
        head.push_str(&format!("Content-Range: {range}\r\n"));
    }
    if ranges {
        head.push_str("Accept-Ranges: bytes\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).map_err(|e| e.to_string())
}

fn mime(kind: &str) -> &str {
    if kind == "hls" {
        "application/vnd.apple.mpegurl"
    } else {
        "application/dash+xml"
    }
}

fn manifest_kind(url: &str, content_type: &str, first: &[u8]) -> Option<&'static str> {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let kind = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    // The fixed-size sniff window can end in the middle of a UTF-8 scalar.
    let valid = std::str::from_utf8(first).unwrap_or_else(|error| {
        std::str::from_utf8(&first[..error.valid_up_to()]).unwrap_or_default()
    });
    let text = valid.trim_start_matches('\u{feff}').trim_start();
    if path.ends_with(".m3u8")
        || path.ends_with(".m3u")
        || kind.contains("mpegurl")
        || text.starts_with("#EXTM3U")
    {
        Some("hls")
    } else if path.ends_with(".mpd")
        || kind == "application/dash+xml"
        || text.starts_with('<') && (text.contains("<MPD") || text.contains(":MPD"))
    {
        Some("dash")
    } else {
        None
    }
}

fn rewrite_hls(
    text: &str,
    base: &str,
    mut route: impl FnMut(String) -> Result<String, String>,
) -> Result<String, String> {
    if !text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U")
    {
        return Err("HLS 清单无效".into());
    }
    let mut out = String::new();
    let mut count = 0;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-CONTENT-STEERING:") {
            continue;
        }
        let mut edits = Vec::new();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            edits.push((0..line.len(), trimmed));
        } else if trimmed.starts_with('#') {
            // Covers keys, maps, alternate tracks and LL-HLS hints without dropping tags.
            let mut pos = 0;
            while let Some(i) = line[pos..].find("URI=\"") {
                let start = pos + i + 5;
                if start > 5 && !matches!(line.as_bytes()[start - 6], b':' | b',') {
                    pos = start;
                    continue;
                }
                let end = start + line[start..].find('"').ok_or("HLS URI 未闭合")?;
                edits.push((start..end, &line[start..end]));
                pos = end + 1;
            }
        }
        let mut from = 0;
        for (span, reference) in edits {
            count += 1;
            if count > MAX_REFERENCES || reference.contains("{$") {
                return Err("HLS 清单引用超限或包含未解析变量".into());
            }
            out.push_str(&line[from..span.start]);
            // Inline keys do not need credentials or a network request.
            if reference.starts_with("data:") {
                out.push_str(reference);
            } else {
                out.push_str(&route(crate::media::resolve_http_uri(base, reference))?);
            }
            from = span.end;
        }
        out.push_str(&line[from..]);
        out.push('\n');
    }
    Ok(out)
}

fn template_variables(url: &str) -> Result<Vec<String>, String> {
    let mut variables = Vec::new();
    let mut rest = url;
    while let Some(start) = rest.find('$') {
        rest = &rest[start + 1..];
        if let Some(next) = rest.strip_prefix('$') {
            rest = next;
            continue;
        }
        let end = rest.find('$').ok_or("DASH 模板未闭合")?;
        let token = &rest[..end];
        let name = token.split('%').next().unwrap_or(token);
        if !matches!(name, "Number" | "Time" | "SubNumber") {
            return Err("DASH 模板变量无效".into());
        }
        template_width(token)?;
        if !variables.iter().any(|item| item == name) {
            variables.push(name.to_string());
        }
        rest = &rest[end + 1..];
    }
    Ok(variables)
}

fn template_width(token: &str) -> Result<usize, String> {
    let Some((_, format)) = token.split_once('%') else {
        return Ok(0);
    };
    let width = format
        .strip_prefix('0')
        .and_then(|v| v.strip_suffix('d'))
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v <= 20)
        .ok_or("DASH 模板格式无效")?;
    Ok(width)
}

fn instantiate_template(url: &str, values: &[&str]) -> Result<String, String> {
    let variables = template_variables(url)?;
    if variables.len() != values.len() {
        return Err("DASH 模板参数不匹配".into());
    }
    let mut numbers = HashMap::new();
    for (name, value) in variables.iter().zip(values) {
        if value.is_empty() || value.len() > 20 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err("DASH 模板参数无效".into());
        }
        numbers.insert(
            name.as_str(),
            value.parse::<u64>().map_err(|_| "DASH 模板参数超限")?,
        );
    }
    expand_template(url, |token| {
        let name = token.split('%').next().unwrap_or(token);
        let number = numbers.get(name).ok_or("DASH 模板变量缺失")?;
        Ok(format!("{number:0width$}", width = template_width(token)?))
    })
    .map(|url| url.replace("$$", "$"))
}

fn expand_template(
    text: &str,
    mut replace: impl FnMut(&str) -> Result<String, String>,
) -> Result<String, String> {
    const MAX_TEMPLATE_BYTES: usize = 16 * 1024;
    if text.len() > MAX_TEMPLATE_BYTES {
        return Err("DASH 模板地址过长".into());
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        if let Some(next) = rest.strip_prefix('$') {
            out.push_str("$$");
            rest = next;
            continue;
        }
        let end = rest.find('$').ok_or("DASH 模板未闭合")?;
        let replacement = replace(&rest[..end])?;
        if out.len().saturating_add(replacement.len()) > MAX_TEMPLATE_BYTES {
            return Err("DASH 模板地址过长".into());
        }
        out.push_str(&replacement);
        rest = &rest[end + 1..];
    }
    if out.len() + rest.len() > MAX_TEMPLATE_BYTES {
        return Err("DASH 模板地址过长".into());
    }
    out.push_str(rest);
    Ok(out)
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
        .replace('>', "&gt;")
}

fn rewrite_dash(
    text: &str,
    base: &str,
    mut route: impl FnMut(String, bool) -> Result<String, String>,
) -> Result<String, String> {
    let options = roxmltree::ParsingOptions {
        nodes_limit: 100_000,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(text, options)
        .map_err(|_| "DASH XML 无效或节点超限")?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        return Err("DASH 根节点无效".into());
    }
    if root.descendants().any(|node| {
        node.attributes()
            .any(|a| a.namespace() == Some("http://www.w3.org/1999/xlink") && a.name() == "href")
    }) {
        return Err("暂不支持引用外部 XML 的投屏清单".into());
    }
    let namespace = root.tag_name().namespace();
    let is = |node: roxmltree::Node<'_, '_>, name: &str| {
        node.is_element()
            && node.tag_name().namespace() == namespace
            && node.tag_name().name() == name
    };
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut count = 0;
    let mut remaining_output = crate::media::MAX_MANIFEST_BYTES as usize;
    // Flatten inherited addressing per representation before rewriting URLs. A
    // parent's template may use a different child BaseURL for every rendition.
    for representation in root
        .descendants()
        .filter(|node| is(*node, "Representation"))
    {
        let mut ancestors: Vec<_> = representation
            .ancestors()
            .filter(|n| n.is_element())
            .collect();
        ancestors.reverse();
        let mut effective_base = base.to_string();
        let mut addressing = Vec::new();
        for ancestor in &ancestors {
            if let Some(xml_base) =
                ancestor.attribute(("http://www.w3.org/XML/1998/namespace", "base"))
            {
                effective_base = crate::media::resolve_http_uri(&effective_base, xml_base);
                if effective_base.is_empty() {
                    return Err("DASH xml:base 无效".into());
                }
            }
            if let Some(node) = ancestor.children().find(|n| is(*n, "BaseURL")) {
                if let Some(xml_base) =
                    node.attribute(("http://www.w3.org/XML/1998/namespace", "base"))
                {
                    effective_base = crate::media::resolve_http_uri(&effective_base, xml_base);
                }
                effective_base =
                    crate::media::resolve_http_uri(&effective_base, node.text().unwrap_or(""));
                if effective_base.is_empty() {
                    return Err("DASH BaseURL 无效".into());
                }
            }
            if let Some(node) = ancestor.children().find(|n| {
                ["SegmentTemplate", "SegmentList", "SegmentBase"]
                    .iter()
                    .any(|name| is(*n, name))
            }) {
                if addressing
                    .last()
                    .is_some_and(|old: &roxmltree::Node<'_, '_>| {
                        old.tag_name().name() != node.tag_name().name()
                    })
                {
                    addressing.clear();
                }
                addressing.push(node);
            }
        }
        let prefix = representation
            .lookup_prefix(namespace.unwrap_or(""))
            .map(|p| format!("{p}:"))
            .unwrap_or_default();
        let mut appended = String::new();
        if let Some(nearest) = addressing.last() {
            let name = nearest.tag_name().name();
            let mut attributes = BTreeMap::new();
            let mut children = BTreeMap::new();
            for node in &addressing {
                for attribute in node.attributes() {
                    if attribute.namespace().is_none() {
                        attributes.insert(attribute.name(), attribute.value());
                    }
                }
                let mut local_children = BTreeMap::new();
                for child in node.children().filter(|n| n.is_element()) {
                    // SegmentURL is an ordered list; inherit the whole list from
                    // the nearest SegmentList that actually defines one.
                    let key = child.tag_name().name();
                    local_children
                        .entry(key)
                        .or_insert_with(Vec::new)
                        .push(child);
                }
                children.extend(local_children);
            }
            let mut rewrite = |reference: &str, is_template: bool| -> Result<String, String> {
                count += 1;
                if count > MAX_REFERENCES {
                    return Err("DASH 清单引用超限".into());
                }
                if is_template {
                    let reference = expand_template(reference, |token| {
                        if token == "RepresentationID" {
                            return representation
                                .attribute("id")
                                .map(str::to_string)
                                .ok_or("DASH RepresentationID 缺失".into());
                        }
                        if token.split('%').next() == Some("Bandwidth") {
                            let value = representation
                                .attribute("bandwidth")
                                .and_then(|v| v.parse::<u64>().ok())
                                .ok_or("DASH Bandwidth 缺失")?;
                            return Ok(format!("{value:0width$}", width = template_width(token)?));
                        }
                        Ok(format!("${token}$"))
                    })?;
                    route(
                        crate::media::resolve_http_uri(&effective_base, &reference),
                        true,
                    )
                } else {
                    route(
                        crate::media::resolve_http_uri(&effective_base, reference),
                        false,
                    )
                }
            };
            appended.push_str(&format!(
                "<{prefix}BaseURL>{}</{prefix}BaseURL>",
                xml_escape(&rewrite(&effective_base, false)?)
            ));
            let template_element = name == "SegmentTemplate";
            appended.push_str(&format!("<{prefix}{name}"));
            for (attr_name, value) in attributes {
                let value = if matches!(attr_name, "media" | "initialization" | "index") {
                    rewrite(value, template_element)?
                } else {
                    value.to_string()
                };
                appended.push_str(&format!(" {attr_name}=\"{}\"", xml_escape(&value)));
            }
            appended.push('>');
            for nodes in children.values() {
                for node in nodes {
                    let raw = &text[node.range()];
                    if raw.len().saturating_add(appended.len()) > remaining_output {
                        return Err("DASH 投屏清单展开超过长度上限".into());
                    }
                    let mut local_edits = Vec::new();
                    for descendant in node.descendants().filter(|n| n.is_element()) {
                        for attribute in descendant
                            .attributes()
                            .filter(|a| matches!(a.name(), "sourceURL" | "media" | "index"))
                        {
                            let span = attribute.range_value();
                            local_edits.push((
                                span.start - node.range().start..span.end - node.range().start,
                                xml_escape(&rewrite(attribute.value(), false)?),
                            ));
                        }
                    }
                    appended.push_str(&apply_edits(raw, local_edits)?);
                }
            }
            appended.push_str(&format!("</{prefix}{name}>"));
        } else {
            count += 1;
            if count > MAX_REFERENCES {
                return Err("DASH 清单引用超限".into());
            }
            appended.push_str(&format!(
                "<{prefix}BaseURL>{}</{prefix}BaseURL>",
                xml_escape(&route(effective_base, false)?)
            ));
        }
        remaining_output = remaining_output
            .checked_sub(appended.len())
            .ok_or("DASH 投屏清单展开超过长度上限")?;
        let span = representation.range();
        let raw = &text[span.clone()];
        if raw.ends_with("/>") {
            edits.push((
                span.end - 2..span.end,
                format!(">{appended}</{prefix}Representation>"),
            ));
        } else {
            let closing = span.start + raw.rfind("</").ok_or("DASH Representation 未闭合")?;
            edits.push((closing..closing, appended));
        }
    }
    for node in root.descendants().filter(|node| node.is_element()) {
        let name = node.tag_name().name();
        if node.tag_name().namespace() != namespace {
            continue;
        }
        if let Some(attribute) =
            node.attribute_node(("http://www.w3.org/XML/1998/namespace", "base"))
        {
            if matches!(name, "MPD" | "Period" | "AdaptationSet" | "Representation") {
                edits.push((attribute.range(), String::new()));
            } else if name != "BaseURL" {
                return Err("暂不支持此节点的 DASH xml:base".into());
            }
        }
        if matches!(
            name,
            "BaseURL" | "SegmentTemplate" | "SegmentList" | "SegmentBase"
        ) && node.parent().is_some_and(|p| {
            matches!(
                p.tag_name().name(),
                "MPD" | "Period" | "AdaptationSet" | "Representation"
            )
        }) {
            edits.push((node.range(), String::new()));
        }
        // Reloads stay on the local mount. Timing metadata may still be read
        // from its explicitly registered URL; no open upstream URL parameter.
        if matches!(name, "Location" | "PatchLocation") {
            edits.push((node.range(), String::new()));
        }
        if name == "UTCTiming" {
            if let Some(attr) = node.attribute_node("value").filter(|_| {
                node.attribute("schemeIdUri")
                    .is_some_and(|s| s.contains(":http-"))
            }) {
                edits.push((
                    attr.range_value(),
                    xml_escape(&route(
                        crate::media::resolve_http_uri(base, attr.value()),
                        false,
                    )?),
                ));
            }
        }
    }
    apply_edits(text, edits)
}

fn apply_edits(
    text: &str,
    mut edits: Vec<(std::ops::Range<usize>, String)>,
) -> Result<String, String> {
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = String::new();
    let mut from = 0;
    for (span, replacement) in edits {
        if span.start < from {
            return Err("DASH 清单节点重叠".into());
        }
        out.push_str(&text[from..span.start]);
        out.push_str(&replacement);
        from = span.end;
    }
    out.push_str(&text[from..]);
    Ok(out)
}

#[cfg(test)]
mod tests;
