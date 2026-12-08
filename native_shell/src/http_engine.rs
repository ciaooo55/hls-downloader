//! Range GET into one `payload.downloading`.
//!
//! Loopback/http uses the small TCP client; Windows https uses WinHTTP.
//! Browser identity requests use a bounded curl-impersonate response stream.

mod checkpoints;
pub(crate) use checkpoints::canonical_url_key;
pub(crate) use checkpoints::checkpoint_progress;
pub(crate) use checkpoints::{compare_validators, ValidatorMatch, Validators};
use checkpoints::*;
mod range_scheduler;
use range_scheduler::*;
mod ranges;
pub(crate) use ranges::extract_http_status;
pub(crate) use ranges::retryable_http_status;
use ranges::*;
mod response_body;
pub(crate) use response_body::with_media_response;
use response_body::*;
mod network_scope;
pub(crate) use network_scope::entry_network_scope;
pub(crate) use network_scope::media_network_scope;
pub(crate) use network_scope::public_entry;
pub(crate) use network_scope::set_media_network_scope;
pub(crate) use network_scope::validate_media_target;
pub(crate) use network_scope::NetworkScope;
use network_scope::*;
mod redirects;
pub(crate) use redirects::http_origin;
pub(crate) use redirects::request_origin;
pub(crate) use redirects::same_http_resource;
use redirects::*;
mod metadata;
pub(crate) use metadata::read_metadata;
pub(crate) use metadata::MetadataResponse;
mod curl_transport;
use curl_transport::*;
mod parsing;
pub(crate) use parsing::has_absolute_scheme;
pub(crate) use parsing::ipv6_host;
use parsing::*;
pub(crate) use parsing::{
    http_fetch_url_allowed, remote_resource_url_allowed, sanitize_http_method,
};
mod tcp_transport;
use tcp_transport::*;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

const WRITE_BATCH: usize = 256 * 1024;
const FILE_WRITE_BUFFER: usize = 1024 * 1024;
const DURABLE_CHECKPOINT_BYTES: u64 = 8 * 1024 * 1024;
// 持久检查点（payload sync_data + 记录 sync_all + 原子替换）代价高：实测 32 MiB fsync 约 0.65 s。
// 达到 DURABLE_CHECKPOINT_BYTES 后，同一任务内全部 worker 合计至多每 DURABLE_CHECKPOINT_INTERVAL 提交一次；
// 未同步量超过 DURABLE_CHECKPOINT_MAX_BYTES 时无条件提交，边播边下时保持按字节提交。
// 只影响“何时登记”，不改变“先 flush/sync 再登记”的顺序，崩溃后最多重下未登记的部分。
const DURABLE_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);
const DURABLE_CHECKPOINT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RANGE_ATTEMPTS: u32 = 5;
const MAX_RANGE_RETRY_AFTER: Duration = Duration::from_secs(300);
const ADAPTIVE_INITIAL_CONNECTIONS: usize = 2;
const ADAPTIVE_RAMP_SUCCESSES: usize = 2;
const ADAPTIVE_RAMP_STEP: usize = 2;
const WAF_CURL_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const WAF_CURL_CACHE_MAX_ENTRIES: usize = 256;
// The connection pool is used only by the Windows WinHTTP transport (and tests).
#[cfg_attr(not(windows), allow(dead_code))]
const CONNECT_POOL_PER_KEY: usize = 8;
#[cfg_attr(not(windows), allow(dead_code))]
const CONNECT_POOL_TOTAL: usize = 32;

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
struct IdleHandlePool {
    idle: HashMap<String, Vec<usize>>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl IdleHandlePool {
    fn take(&mut self, key: &str) -> Option<usize> {
        let bucket = self.idle.get_mut(key)?;
        let handle = bucket.pop();
        if bucket.is_empty() {
            self.idle.remove(key);
        }
        handle
    }

    fn put(&mut self, key: String, handle: usize) -> bool {
        if handle == 0 {
            return false;
        }
        let total: usize = self.idle.values().map(Vec::len).sum();
        if total >= CONNECT_POOL_TOTAL {
            return false;
        }
        let bucket = self.idle.entry(key).or_default();
        if bucket.len() >= CONNECT_POOL_PER_KEY || bucket.contains(&handle) {
            return false;
        }
        bucket.push(handle);
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProxyRoute<'a> {
    Direct,
    System,
    Manual(&'a str),
}

pub(crate) fn proxy_route(proxy: &str) -> Result<ProxyRoute<'_>, EngineError> {
    let proxy = proxy.trim();
    if proxy == crate::net_policy::INVALID_MANUAL_PROXY {
        Err(EngineError::Failed(
            "手动代理模式未配置代理服务器地址".into(),
        ))
    } else if proxy.is_empty() || proxy == crate::net_policy::DIRECT_PROXY_SENTINEL {
        Ok(ProxyRoute::Direct)
    } else if proxy == crate::net_policy::SYSTEM_PROXY_SENTINEL {
        Ok(ProxyRoute::System)
    } else {
        Ok(ProxyRoute::Manual(proxy))
    }
}

// WinHTTP named proxies do not accept URL userinfo or SOCKS routes.
fn proxy_needs_curl(proxy: &str) -> bool {
    proxy
        .trim()
        .split_once("://")
        .is_some_and(|(scheme, rest)| {
            scheme.to_ascii_lowercase().starts_with("socks")
                || rest
                    .split(['/', '?', '#'])
                    .next()
                    .is_some_and(|a| a.contains('@'))
        })
}

#[cfg(test)]
#[test]
fn proxy_route_identity_distinguishes_transports() {
    assert_eq!(proxy_route("").unwrap(), ProxyRoute::Direct);
    assert_eq!(
        proxy_route(crate::net_policy::DIRECT_PROXY_SENTINEL).unwrap(),
        ProxyRoute::Direct
    );
    assert_eq!(
        proxy_route(crate::net_policy::SYSTEM_PROXY_SENTINEL).unwrap(),
        ProxyRoute::System
    );
    assert_eq!(
        proxy_route("http://127.0.0.1:8080").unwrap(),
        ProxyRoute::Manual("http://127.0.0.1:8080")
    );
    assert!(matches!(
        proxy_route(crate::net_policy::INVALID_MANUAL_PROXY),
        Err(EngineError::Failed(msg)) if msg == "手动代理模式未配置代理服务器地址"
    ));
}

#[cfg_attr(not(windows), allow(dead_code))]
fn origin_connect_key(proxy: &str, host: &str, port: u16) -> String {
    format!("{proxy}|{host}|{port}")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    pub output: PathBuf,
    #[serde(default = "default_connections")]
    pub connections: usize,
    #[serde(default = "default_chunk_bytes")]
    pub chunk_bytes: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub sequential: bool,
    #[serde(default)]
    pub resume_from: u64,
    #[serde(default)]
    pub proxy: String,
    /// Signature-free identity of the original resource URL.  This is kept
    /// separate from `url` because signed query parameters can rotate while
    /// the underlying object remains the same.
    #[serde(default)]
    pub resource_key: String,
    /// A strong ETag or Last-Modified validator captured by the v6 probe.
    /// It is sent as If-Range and persisted with the native range checkpoint.
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub last_modified: String,
    pub control: PathBuf,
    pub progress: PathBuf,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub body_path: PathBuf,
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// In-memory replay JSON. Never persist this on TaskSpec; it is applied
    /// per request URL so CDN hops do not keep the page Cookie.
    #[serde(default)]
    pub replay_json: String,
    /// 已知媒体范围的浏览器传输正文上限；按解码后的临时文件大小检查。
    /// 普通文件留空，保留服务器不支持 Range 时的整包回退。
    #[serde(default)]
    pub curl_body_limit: Option<u64>,
    #[serde(default)]
    pub origin_boundary: String,
    /// 同一次范围下载的停止信号，仅在内存中传给底层传输。
    #[serde(skip)]
    pub(crate) installer_download: bool,
    #[serde(skip)]
    pub(crate) range_stop: Option<Arc<AtomicBool>>,
}

fn default_connections() -> usize {
    4
}

fn default_chunk_bytes() -> u64 {
    8 * 1024 * 1024
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Run,
    Pause,
    Cancel,
}

#[derive(Debug)]
pub enum EngineError {
    Pause,
    Cancel,
    RangeUnsupported(String),
    Failed(String),
}

impl From<String> for EngineError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpMirrorReport {
    pub url: String,
    pub final_url: String,
    pub state: String,
    pub detail: String,
    pub ranges: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRunReport {
    pub used_url: String,
    pub mirrors: Vec<HttpMirrorReport>,
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pause => write!(formatter, "paused"),
            Self::Cancel => write!(formatter, "canceled"),
            Self::RangeUnsupported(message) => write!(formatter, "{message}"),
            Self::Failed(message) => write!(formatter, "{message}"),
        }
    }
}

pub fn read_control(path: &Path) -> Control {
    // 已注册的运行任务直接读进程内令牌；控制文件每秒至多重读一次（见 task_control）。
    match crate::task_control::current(path) {
        Some(crate::task_control::PAUSE) => return Control::Pause,
        Some(crate::task_control::CANCEL) => return Control::Cancel,
        Some(_) => return Control::Run,
        None => {}
    }
    let text = fs::read_to_string(path).unwrap_or_default();
    match text.trim().to_ascii_lowercase().as_str() {
        "pause" => Control::Pause,
        "cancel" => Control::Cancel,
        _ => Control::Run,
    }
}

pub fn write_progress(path: &Path, downloaded: u64, total: u64, speed: f64, status: &str) {
    let payload = serde_json::json!({
        "downloaded": downloaded,
        "total": total,
        "speed": speed,
        "status": status,
    });
    // 运行任务内的进度文件至多每秒落盘一次，进程内读者使用内存副本；终态立即落盘。
    crate::task_control::publish_progress_file(path, &payload.to_string(), status != "downloading");
}

pub(crate) fn write_media_progress(
    path: &Path,
    downloaded: u64,
    completed: u64,
    total: u64,
    live: bool,
) {
    let payload = serde_json::json!({
        "downloaded": downloaded, "total": 0, "speed": 0,
        "completed_segments": completed, "total_segments": if live { 0 } else { total },
        "status": if live { "recording" } else { "downloading" },
    });
    let finished = !live && total > 0 && completed >= total;
    crate::task_control::publish_progress_file(path, &payload.to_string(), finished);
}

pub(crate) fn write_media_merging(path: &Path) {
    let Some(text) = crate::task_control::read_progress_file(path) else {
        return;
    };
    let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    payload["status"] = "merging".into();
    payload["speed"] = 0.into();
    crate::task_control::publish_progress_file(path, &payload.to_string(), true);
}

// 分片间隙和恢复下载的已有字节不能变成零速率闪烁或瞬时尖峰。
pub(crate) struct TransferRate {
    samples: std::collections::VecDeque<(Instant, u64)>,
}

impl TransferRate {
    pub(crate) fn new(bytes: u64) -> Self {
        Self {
            samples: std::collections::VecDeque::from([(Instant::now(), bytes)]),
        }
    }

    pub(crate) fn sample(&mut self, bytes: u64) -> u64 {
        let now = Instant::now();
        if self
            .samples
            .back()
            .is_some_and(|(_, previous)| bytes < *previous)
        {
            self.samples.clear();
            self.samples.push_back((now, bytes));
        }
        while self.samples.len() > 1
            && now.duration_since(self.samples[1].0) >= Duration::from_secs(3)
        {
            self.samples.pop_front();
        }
        let (at, baseline) = self.samples[0];
        let speed = (bytes.saturating_sub(baseline) as f64
            / now.duration_since(at).as_secs_f64().max(0.5)) as u64;
        self.samples.push_back((now, bytes));
        speed
    }
}

pub fn apply_browser_profile(headers: &mut HashMap<String, String>) {
    if !headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("user-agent"))
        || headers
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case("user-agent") && value.trim().is_empty())
    {
        headers.retain(|key, _| !key.eq_ignore_ascii_case("user-agent"));
        headers.insert("User-Agent".into(), CHROME_UA.into());
    }
    insert_default_header(headers, "Accept", "*/*");
    insert_default_header(headers, "Accept-Language", "en-US,en;q=0.9");
}

fn insert_default_header(headers: &mut HashMap<String, String>, name: &str, value: &str) {
    if !headers.keys().any(|key| key.eq_ignore_ascii_case(name)) {
        headers.insert(name.to_string(), value.to_string());
    }
}

pub fn strip_stale_cloudflare_cookies(
    headers: &HashMap<String, String>,
) -> Option<HashMap<String, String>> {
    let cookie_key = headers
        .keys()
        .find(|key| key.eq_ignore_ascii_case("cookie"))?
        .clone();
    let original = headers.get(&cookie_key)?;
    let mut values = Vec::new();
    let mut changed = false;
    for item in original.split(';') {
        let name = item
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        // __cflb 是源站会话亲和 Cookie，不能当成过期风控凭据删除。
        if name == "__cf_bm" {
            changed = true;
            continue;
        }
        if !item.trim().is_empty() {
            values.push(item.trim().to_string());
        }
    }
    if !changed {
        return None;
    }
    let mut next = headers.clone();
    if values.is_empty() {
        next.remove(&cookie_key);
    } else {
        next.insert(cookie_key, values.join("; "));
    }
    Some(next)
}

fn request_user_agent(headers: &HashMap<String, String>) -> String {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.clone())
        .filter(|value| !value.trim().is_empty() && header_is_wire_safe("User-Agent", value))
        .unwrap_or_else(|| CHROME_UA.to_string())
}

fn curl_impersonate_exe() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("HLS_V7_CURL_IMPERSONATE") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return curl_impersonate_near(dir);
        }
    }
    None
}

/// The curl executable for one request. Tests route specific URL prefixes to a
/// fake curl so the pipe/throttle/control paths run without the bundled tool.
#[cfg_attr(not(test), allow(unused_variables))]
fn curl_exe_for(url: &str) -> Option<PathBuf> {
    #[cfg(test)]
    {
        let overrides = TEST_CURL_OVERRIDES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((_, exe)) = overrides.iter().find(|(prefix, _)| url.starts_with(prefix)) {
            return Some(exe.clone());
        }
    }
    curl_impersonate_exe()
}

#[cfg(test)]
static TEST_CURL_OVERRIDES: std::sync::Mutex<Vec<(String, PathBuf)>> =
    std::sync::Mutex::new(Vec::new());

fn curl_impersonate_near(dir: &Path) -> Option<PathBuf> {
    [
        dir.join("tools")
            .join("curl-impersonate")
            .join("curl-impersonate.exe"),
        dir.join("curl-impersonate.exe"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceProbe {
    pub total: Option<u64>,
    pub accept_ranges: bool,
    pub etag: String,
    pub last_modified: String,
}

pub fn probe_resource(job: &Job) -> Result<ResourceProbe, EngineError> {
    probe_resource_response(job).map(|(probe, _)| probe)
}

fn probe_resource_response(job: &Job) -> Result<(ResourceProbe, FetchResult), EngineError> {
    check_job_control(job)?;
    let fetched = fetch(job, Some("bytes=0-0"))?;
    if fetched.status == 416
        && fetched.content_range.as_deref().is_some_and(|header| {
            let mut parts = header.split_whitespace();
            parts
                .next()
                .is_some_and(|unit| unit.eq_ignore_ascii_case("bytes"))
                && parts.next() == Some("*/0")
                && parts.next().is_none()
        })
    {
        return Ok((
            ResourceProbe {
                total: Some(0),
                accept_ranges: false,
                etag: fetched.etag.clone(),
                last_modified: fetched.last_modified.clone(),
            },
            fetched,
        ));
    }
    if fetched.status != 200 && fetched.status != 206 {
        return Err(EngineError::Failed(format!("HTTP {}", fetched.status)));
    }
    let total = if fetched.content_encoding {
        None
    } else if fetched.status == 206 {
        fetched
            .content_range
            .as_deref()
            .and_then(parse_content_range)
            .and_then(|(_, _, total)| total)
    } else {
        fetched.content_length
    };
    let accept_ranges = fetched.status == 206 && total.is_some() && !fetched.content_encoding;
    Ok((
        ResourceProbe {
            total,
            accept_ranges,
            etag: fetched.etag.clone(),
            last_modified: fetched.last_modified.clone(),
        },
        fetched,
    ))
}

pub fn run_job(job: &Job) -> Result<(), EngineError> {
    run_job_report(job).map(|_| ())
}

fn resolve_job_proxy(job: &Job, url: &str) -> String {
    crate::net_policy::resolve_context_proxy(url, &job.proxy)
}

pub fn run_job_report(job: &Job) -> Result<HttpRunReport, EngineError> {
    run_file_job_report(job, false)
}

pub(crate) fn run_file_job_report(
    job: &Job,
    allow_stream_recording: bool,
) -> Result<HttpRunReport, EngineError> {
    let initial_proxy = resolve_job_proxy(job, &job.url);
    let _network = set_media_network_scope(Some(entry_network_scope(&job.url, &initial_proxy)));
    let normalized_mirrors = crate::mirrors::normalize_mirror_urls(&job.url, &job.mirrors);
    let mut reports: Vec<HttpMirrorReport> = normalized_mirrors
        .iter()
        .map(|url| HttpMirrorReport {
            url: url.clone(),
            final_url: String::new(),
            state: "pending".into(),
            detail: String::new(),
            ranges: false,
        })
        .collect();
    let mut urls = vec![job.url.clone()];
    urls.extend(normalized_mirrors);
    let mut last = EngineError::Failed("job url missing".into());
    let probe_allowed = request_method(job) == "GET";
    let mut identity: Option<(Option<u64>, String)> = None;
    if job.total > 0 || !job.etag.trim().is_empty() {
        identity = Some(((job.total > 0).then_some(job.total), job.etag.clone()));
    }
    let mut base_job = job.clone();
    for (index, url) in urls.into_iter().enumerate() {
        let mut attempt = base_job.clone();
        attempt.url = url;
        attempt.proxy = resolve_job_proxy(job, &attempt.url);
        if range_validator(&base_job).is_empty() {
            // A newly probed validator cannot identify a prefix saved without one.
            attempt.resume_from = 0;
        }
        if index > 0 {
            // Mirrors may emit distinct origin-local ETag / Last-Modified headers
            // for identical entity bytes; never send primary's validator to mirrors.
            attempt.etag.clear();
            attempt.last_modified.clear();
            if attempt.sequential {
                attempt.resume_from = 0;
            }
            let replay = job_replay_json(job);
            drop_cross_origin_secrets(&mut attempt.headers, &replay, &job.url, &attempt.url);
            attempt.replay_json = replay;
        }
        let has_partial = attempt.resume_from > 0
            || (completed_ranges_path(&attempt).exists()
                && attempt.output.metadata().is_ok_and(|meta| meta.len() > 0));
        let mut initial_response = None;
        let mut session_accept_ranges = false;
        if probe_allowed
            && !attempt.sequential
            && (attempt.total == 0
                || index > 0
                || (strong_etag(&attempt.etag).is_empty()
                    && attempt.last_modified.trim().is_empty()))
        {
            let mut probe_attempt = attempt.clone();
            if index == 0 && !has_partial {
                probe_attempt.etag.clear();
                probe_attempt.last_modified.clear();
            }
            match probe_resource_response(&probe_attempt) {
                Ok((probe, response)) => {
                    if index > 0 {
                        if let Some((len, etag)) = &identity {
                            let cross_origin_etag = if len.is_some() { "" } else { etag.as_str() };
                            match crate::mirrors::mirror_identity(
                                *len,
                                cross_origin_etag,
                                probe.total,
                                &probe.etag,
                            ) {
                                crate::mirrors::MirrorIdentity::Mismatch => {
                                    last = EngineError::Failed("mirror identity mismatch".into());
                                    let report = &mut reports[index - 1];
                                    report.state = "skipped".into();
                                    report.detail = "资源身份不一致".into();
                                    continue;
                                }
                                // Equal length alone may start a new download from this
                                // mirror, never splice onto bytes fetched from another source.
                                crate::mirrors::MirrorIdentity::LengthOnly => {
                                    let _ = crate::range_cache::remove(&completed_ranges_path(
                                        &attempt,
                                    ));
                                }
                                // Old bytes are still reused only through checkpoint_matches.
                                crate::mirrors::MirrorIdentity::Validated => {}
                            }
                        } else {
                            identity = Some((probe.total, probe.etag.clone()));
                        }
                    } else {
                        identity = Some((probe.total, probe.etag.clone()));
                    }
                    if index == 0 && !has_partial {
                        base_job.total = probe.total.unwrap_or(0);
                        base_job.etag = probe.etag;
                        base_job.last_modified = probe.last_modified;
                        attempt.total = base_job.total;
                        attempt.etag = base_job.etag.clone();
                        attempt.last_modified = base_job.last_modified.clone();
                    } else if index > 0 {
                        attempt.total = probe.total.unwrap_or(attempt.total);
                        attempt.etag = probe.etag;
                        attempt.last_modified = probe.last_modified;
                    } else {
                        if attempt.total == 0 {
                            if let Some(total) = probe.total {
                                attempt.total = total;
                            }
                        }
                        if strong_etag(&attempt.etag).is_empty() {
                            attempt.etag = probe.etag;
                        }
                        if attempt.last_modified.is_empty() {
                            attempt.last_modified = probe.last_modified;
                        }
                    }
                    if !probe.accept_ranges || attempt.total == 0 {
                        attempt.sequential = true;
                    } else if response.accept_ranges {
                        session_accept_ranges = true;
                    }
                    // A 200 already owns the complete entity. Do not consume a
                    // one-use URL again merely because its server ignores Range.
                    if response.status == 200
                        && attempt.resume_from == 0
                        && !response.content_encoding
                    {
                        initial_response = Some(response);
                    }
                }
                Err(error) => {
                    if matches!(error, EngineError::Pause | EngineError::Cancel) {
                        return Err(error);
                    }
                    if index > 0 {
                        let report = &mut reports[index - 1];
                        report.state = "failed".into();
                        report.detail = error.to_string();
                    }
                    last = error;
                    continue;
                }
            }
        }
        match run_job_once(
            &attempt,
            initial_response,
            session_accept_ranges,
            allow_stream_recording,
        ) {
            Ok(()) => {
                if index > 0 {
                    let report = &mut reports[index - 1];
                    report.final_url = attempt.url.clone();
                    report.state = "active".into();
                    report.detail = "下载已使用此地址".into();
                    report.ranges = !attempt.sequential;
                }
                reports
                    .iter_mut()
                    .filter(|item| item.state == "pending")
                    .for_each(|item| {
                        item.state = "skipped".into();
                        item.detail = "已有可用地址，未请求".into();
                    });
                return Ok(HttpRunReport {
                    used_url: attempt.url,
                    mirrors: reports,
                });
            }
            Err(error) => {
                if matches!(error, EngineError::Pause | EngineError::Cancel) {
                    return Err(error);
                }
                if index > 0 {
                    let report = &mut reports[index - 1];
                    report.state = "failed".into();
                    report.detail = error.to_string();
                    report.ranges = !attempt.sequential;
                }
                last = error;
            }
        }
    }
    Err(last)
}

fn run_job_once(
    job: &Job,
    initial_response: Option<FetchResult>,
    session_accept_ranges: bool,
    allow_stream_recording: bool,
) -> Result<(), EngineError> {
    if job.url.trim().is_empty() {
        return Err(EngineError::Failed("job url missing".into()));
    }
    if let Some(parent) = job.output.parent() {
        fs::create_dir_all(parent).map_err(|err| EngineError::Failed(err.to_string()))?;
    }
    match read_control(&job.control) {
        Control::Pause => return Err(EngineError::Pause),
        Control::Cancel => return Err(EngineError::Cancel),
        Control::Run => {}
    }
    // A HEAD job must take the sequential path even when it carries a total: a
    // HEAD range response is 206 + Content-Range with no body, so the range
    // workers read zero bytes forever and the job dies as "made no progress
    // after 5 attempts" although nothing was ever going to arrive.  Read the
    // method through `request_method` so `" Head"` is routed exactly like the
    // wire request, matching the exemption inside `download_sequential`.
    if request_method(job).eq_ignore_ascii_case("POST")
        || request_method(job).eq_ignore_ascii_case("HEAD")
        || job.sequential
        || job.total == 0
    {
        let _ = crate::range_cache::remove(&completed_ranges_path(job));
        remove_active_ranges(&job.progress);
        download_sequential(job, initial_response, allow_stream_recording)
    } else {
        download_ranges(job, session_accept_ranges)
    }
}

pub(crate) fn fetch_bytes_limited(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    limit: u64,
) -> Result<(u16, Vec<u8>), EngineError> {
    fetch_manifest_bytes(url, headers, proxy, false, limit).map(|(status, body, _)| (status, body))
}

#[cfg(test)]
pub fn fetch_hls_bytes(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
) -> Result<(u16, Vec<u8>), EngineError> {
    fetch_bytes_with_transport(url, headers, proxy, true, None)
        .map(|(status, body, _)| (status, body))
}

pub(crate) fn fetch_hls_bytes_limited(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    limit: u64,
) -> Result<(u16, Vec<u8>), EngineError> {
    fetch_manifest_bytes(url, headers, proxy, true, limit).map(|(status, body, _)| (status, body))
}

pub(crate) fn fetch_manifest_bytes(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    browser_first: bool,
    limit: u64,
) -> Result<(u16, Vec<u8>, String), EngineError> {
    fetch_bytes_with_transport(url, headers, proxy, browser_first, Some(limit))
}

fn fetch_bytes_with_transport(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    browser_first: bool,
    limit: Option<u64>,
) -> Result<(u16, Vec<u8>, String), EngineError> {
    if !http_fetch_url_allowed(url) {
        return Err(EngineError::Failed("url must be http(s)".into()));
    }
    // 子请求继承下载任务的控制文件；无任务上下文时不创建临时目录或控制文件（curl 路径按需懒创建）。
    let control = crate::net_policy::current_throttle_context()
        .map(|context| context.control)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_default();
    let job = Job {
        url: url.to_string(),
        headers: headers.clone(),
        output: PathBuf::new(),
        connections: 1,
        chunk_bytes: 64 * 1024,
        total: 0,
        sequential: true,
        resume_from: 0,
        proxy: proxy.to_string(),
        resource_key: url.to_string(),
        etag: String::new(),
        last_modified: String::new(),
        control,
        progress: PathBuf::new(),
        method: "GET".into(),
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: String::new(),
        curl_body_limit: limit,
        range_stop: None,
        installer_download: false,
        origin_boundary: String::new(),
    };
    let fetched = if browser_first {
        fetch_browser_first(&job, None)?
    } else {
        fetch(&job, None)?
    };
    let status = fetched.status;
    if !(200..300).contains(&status) && status != 304 {
        check_job_control(&job)?;
        return Ok((status, Vec::new(), fetched.final_url));
    }
    let expected_length = if matches!(status, 200 | 206) {
        full_entity_length(&fetched)?
    } else {
        fetched.content_length
    };
    if status != 304
        && limit.is_some_and(|limit| expected_length.is_some_and(|length| length > limit))
    {
        return Err(EngineError::Failed(
            "metadata response exceeds byte limit".into(),
        ));
    }
    let mut body = Vec::new();
    let mut reader = fetched
        .body
        .take(limit.map_or(u64::MAX, |limit| limit.saturating_add(1)));
    let mut buffer = [0; 64 * 1024];
    let mut last_control = Instant::now();
    loop {
        if last_control.elapsed() >= Duration::from_millis(50) {
            check_job_control(&job)?;
            last_control = Instant::now();
        }
        let count = reader.read(&mut buffer).map_err(|error| {
            check_job_control(&job)
                .err()
                .unwrap_or_else(|| EngineError::Failed(error.to_string()))
        })?;
        if count == 0 {
            break;
        }
        if limit.is_some_and(|limit| body.len() as u64 + count as u64 > limit) {
            return Err(EngineError::Failed(
                "metadata response exceeds byte limit".into(),
            ));
        }
        crate::net_policy::consume(count, || check_job_control(&job))?;
        body.extend_from_slice(&buffer[..count]);
    }
    if matches!(status, 200 | 206) {
        if let Some(expected) = expected_length.filter(|&expected| expected != body.len() as u64) {
            return Err(EngineError::Failed(format!(
                "incomplete response body: received {} bytes, expected {expected}",
                body.len()
            )));
        }
    }
    check_job_control(&job)?;
    Ok((status, body, fetched.final_url))
}

/// Distinguish retryable transport failures from terminal disk/decryption errors.
#[derive(Debug)]
pub(crate) enum MediaTransferError {
    Transfer(EngineError),
    Output(std::io::Error),
}

impl From<EngineError> for MediaTransferError {
    fn from(error: EngineError) -> Self {
        Self::Transfer(error)
    }
}

impl From<std::io::Error> for MediaTransferError {
    fn from(error: std::io::Error) -> Self {
        Self::Output(error)
    }
}

impl std::fmt::Display for MediaTransferError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transfer(error) => error.fmt(formatter),
            Self::Output(error) => error.fmt(formatter),
        }
    }
}

/// Copies one HLS entity through the existing credential/transport path.
/// Output is provisional until length, decryption and durability checks succeed.
pub(crate) fn copy_hls_body(
    job: &Job,
    range: Option<(u64, u64)>,
    writer: &mut impl Write,
) -> Result<(), MediaTransferError> {
    check_job_control(job)?;
    let fetched = if let Some((start, length)) = range {
        let end = length
            .checked_sub(1)
            .and_then(|last| start.checked_add(last))
            .ok_or_else(|| {
                EngineError::RangeUnsupported("byte range is empty or overflows".into())
            })?;
        fetch_exact_range(job, start, end, true)?
    } else {
        let fetched = fetch_browser_first(job, None)?;
        if !matches!(fetched.status, 200 | 206) {
            return Err(EngineError::Failed(format!("HLS media HTTP {}", fetched.status)).into());
        }
        fetched
    };
    let expected = match range {
        Some((_, length)) => Some(length),
        None => full_entity_length(&fetched)?,
    };
    let mut body = fetched
        .body
        .take(expected.map_or(u64::MAX, |length| length.saturating_add(1)));
    let mut received = 0u64;
    let mut buffer = [0; 64 * 1024];
    let mut last_control = Instant::now();
    loop {
        if last_control.elapsed() >= Duration::from_millis(50) {
            check_job_control(job)?;
            last_control = Instant::now();
        }
        let count = body.read(&mut buffer).map_err(|error| {
            check_job_control(job)
                .err()
                .unwrap_or_else(|| EngineError::Failed(error.to_string()))
        })?;
        if count == 0 {
            break;
        }
        if expected.is_some_and(|length| count as u64 > length - received) {
            return Err(EngineError::Failed(if range.is_some() {
                "byte range response exceeds requested length".into()
            } else {
                "media response exceeds expected length".into()
            })
            .into());
        }
        crate::net_policy::consume(count, || check_job_control(job))?;
        writer.write_all(&buffer[..count])?;
        received += count as u64;
    }
    if let Some(length) = expected.filter(|&length| received != length) {
        return Err(EngineError::Failed(format!(
            "incomplete response body: received {received} bytes, expected {length}"
        ))
        .into());
    }
    check_job_control(job)?;
    Ok(())
}

#[cfg(test)]
pub fn fetch_hls_bytes_range(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    start: u64,
    length: u64,
) -> Result<Vec<u8>, EngineError> {
    fetch_bytes_range_with_transport(url, headers, proxy, start, length, true, None)
}

pub(crate) fn fetch_index_bytes_range(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    start: u64,
    length: u64,
    control: &Path,
) -> Result<Vec<u8>, EngineError> {
    check_control(control)?;
    fetch_bytes_range_with_transport(url, headers, proxy, start, length, false, Some(control))
}

fn fetch_bytes_range_with_transport(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    start: u64,
    length: u64,
    browser_first: bool,
    task_control: Option<&Path>,
) -> Result<Vec<u8>, EngineError> {
    if !http_fetch_url_allowed(url) {
        return Err(EngineError::Failed("url must be http(s)".into()));
    }
    if length == 0 {
        return Err(EngineError::RangeUnsupported("byte range is empty".into()));
    }
    let end = start
        .checked_add(length - 1)
        .ok_or_else(|| EngineError::RangeUnsupported("byte range overflows".into()))?;
    let control = task_control
        .map(Path::to_path_buf)
        .or_else(|| {
            crate::net_policy::current_throttle_context()
                .map(|context| context.control)
                .filter(|path| !path.as_os_str().is_empty())
        })
        .unwrap_or_default();
    let job = Job {
        url: url.to_string(),
        headers: headers.clone(),
        output: PathBuf::new(),
        connections: 1,
        chunk_bytes: 64 * 1024,
        total: 0,
        sequential: true,
        resume_from: 0,
        proxy: proxy.to_string(),
        resource_key: url.to_string(),
        etag: String::new(),
        last_modified: String::new(),
        control,
        progress: PathBuf::new(),
        method: "GET".into(),
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: String::new(),
        curl_body_limit: Some(length),
        range_stop: None,
        installer_download: false,
        origin_boundary: String::new(),
    };
    let fetched = fetch_exact_range(&job, start, end, browser_first)?;
    let mut body = Vec::new();
    // 多读一个字节用于判定超长；每块读取时继续遵守暂停与限速。
    let mut reader = fetched.body.take(length.saturating_add(1));
    let mut buffer = [0u8; 64 * 1024];
    loop {
        check_job_control(&job)?;
        let count = reader.read(&mut buffer).map_err(|error| {
            check_job_control(&job)
                .err()
                .unwrap_or_else(|| EngineError::Failed(error.to_string()))
        })?;
        if count == 0 {
            break;
        }
        if count as u64 > length - body.len() as u64 {
            return Err(EngineError::Failed(
                "byte range response exceeds requested length".into(),
            ));
        }
        crate::net_policy::consume(count, || check_job_control(&job))?;
        body.extend_from_slice(&buffer[..count]);
    }
    if body.len() as u64 != length {
        return Err(EngineError::Failed(format!(
            "incomplete response body: byte range length {} != {length}",
            body.len()
        )));
    }
    check_job_control(&job)?;
    Ok(body)
}

fn fetch_exact_range(
    job: &Job,
    start: u64,
    end: u64,
    browser_first: bool,
) -> Result<FetchResult, EngineError> {
    let range = format!("bytes={start}-{end}");
    let fetched = if browser_first {
        fetch_browser_first(job, Some(&range))?
    } else {
        fetch(job, Some(&range))?
    };
    if fetched.status != 206 {
        return Err(EngineError::Failed(format!(
            "HTTP {}: byte range requires status 206",
            fetched.status
        )));
    }
    if fetched.content_encoding {
        return Err(EngineError::RangeUnsupported(
            "byte range response is not identity encoded".into(),
        ));
    }
    require_response_identity(job, &fetched)?;
    match parse_content_range(fetched.content_range.as_deref().unwrap_or("")) {
        Some((actual_start, actual_end, _)) if actual_start == start && actual_end == end => {}
        Some((actual_start, actual_end, _)) => {
            return Err(EngineError::RangeUnsupported(format!(
                "Content-Range {actual_start}-{actual_end} != {start}-{end}"
            )))
        }
        None => {
            return Err(EngineError::RangeUnsupported(
                "byte range response missing valid Content-Range".into(),
            ))
        }
    }
    let length = end - start + 1;
    if let Some(size) = fetched.content_length {
        if size != length {
            return Err(EngineError::Failed(format!(
                "byte range Content-Length {size} != {length}"
            )));
        }
    }
    Ok(fetched)
}

/// Download an exact media range without whole-resource fallback or buffering.
/// The caller may publish/checkpoint the file only after this succeeds.
pub(crate) fn download_bytes_range(job: &Job, start: u64, length: u64) -> Result<(), EngineError> {
    let end = length
        .checked_sub(1)
        .and_then(|last| start.checked_add(last))
        .ok_or_else(|| EngineError::RangeUnsupported("byte range is empty or overflows".into()))?;
    check_job_control(job)?;
    let fetched = fetch_exact_range(job, start, end, false)?;
    let mut file =
        fs::File::create(&job.output).map_err(|error| EngineError::Failed(error.to_string()))?;
    let mut body = fetched.body.take(length.saturating_add(1));
    let mut buffer = [0u8; 64 * 1024];
    let mut received = 0;
    loop {
        check_job_control(job)?;
        let count = body.read(&mut buffer).map_err(|error| {
            check_job_control(job)
                .err()
                .unwrap_or_else(|| EngineError::Failed(error.to_string()))
        })?;
        if count == 0 {
            break;
        }
        if count as u64 > length - received {
            return Err(EngineError::Failed(
                "byte range response exceeds requested length".into(),
            ));
        }
        crate::net_policy::consume(count, || check_job_control(job))?;
        file.write_all(&buffer[..count])
            .map_err(|error| EngineError::Failed(error.to_string()))?;
        received += count as u64;
    }
    if received != length {
        return Err(EngineError::Failed(format!(
            "incomplete response body: byte range length {received} != {length}"
        )));
    }
    file.sync_data()
        .map_err(|error| EngineError::Failed(error.to_string()))?;
    Ok(())
}

thread_local! {
    static RANGE_OUTER_STOP: std::cell::RefCell<Option<Arc<AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

struct RangeOuterStopScope(Option<Arc<AtomicBool>>);

impl Drop for RangeOuterStopScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        RANGE_OUTER_STOP.with(|slot| {
            *slot.borrow_mut() = previous;
        });
    }
}

fn set_range_outer_stop(outer_stop: Option<Arc<AtomicBool>>) -> RangeOuterStopScope {
    let previous =
        RANGE_OUTER_STOP.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), outer_stop));
    RangeOuterStopScope(previous)
}

fn current_range_outer_stop() -> Option<Arc<AtomicBool>> {
    RANGE_OUTER_STOP.with(|slot| slot.borrow().clone())
}

fn range_outer_stopped() -> bool {
    RANGE_OUTER_STOP.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    })
}

fn check_transfer_control(path: &Path, stop: Option<&AtomicBool>) -> Result<(), EngineError> {
    check_transfer_control_with_outer(path, stop, None)
}

fn check_transfer_control_with_outer(
    path: &Path,
    stop: Option<&AtomicBool>,
    outer_stop: Option<&AtomicBool>,
) -> Result<(), EngineError> {
    check_control(path)?;
    if stop.is_some_and(|stop| stop.load(Ordering::SeqCst))
        || outer_stop.is_some_and(|stop| stop.load(Ordering::SeqCst))
        || range_outer_stopped()
    {
        return Err(EngineError::Cancel);
    }
    Ok(())
}

fn check_job_control(job: &Job) -> Result<(), EngineError> {
    check_transfer_control(&job.control, job.range_stop.as_deref())
}

fn check_control(path: &Path) -> Result<(), EngineError> {
    if MEDIA_CANCELED.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .is_some_and(MediaCancellation::stopped)
    }) {
        return Err(EngineError::Cancel);
    }
    match read_control(path) {
        Control::Run => Ok(()),
        Control::Pause => Err(EngineError::Pause),
        Control::Cancel => Err(EngineError::Cancel),
    }
}

fn mark_file_sparse(_file: &File) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        const FSCTL_SET_SPARSE: u32 = 0x000900C4;
        let mut returned = 0u32;
        // SAFETY: `_file` owns a valid open Win32 file handle for the duration of this
        // synchronous `DeviceIoControl` call (`lpOverlapped` is null), `FSCTL_SET_SPARSE`
        // takes no input/output buffers, and `returned` is a writable `u32` stack variable.
        unsafe {
            let _ = DeviceIoControl(
                _file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                0,
                &mut returned,
                core::ptr::null_mut(),
            );
        }
    }
}

fn download_sequential(
    job: &Job,
    initial_response: Option<FetchResult>,
    allow_stream_recording: bool,
) -> Result<(), EngineError> {
    // One connection, one slot of the global / per-host connection budget.
    let _connection = crate::net_policy::acquire(&job.url, || check_job_control(job))?;
    let resume_from = if request_method(job) == "GET" && job.resume_from > 0 && job.output.exists()
    {
        job.resume_from
            .min(job.output.metadata().map(|meta| meta.len()).unwrap_or(0))
    } else {
        0
    };
    let range = if resume_from > 0 {
        Some(format!("bytes={resume_from}-"))
    } else {
        None
    };
    let fetched = match initial_response {
        Some(response) => response,
        None => fetch(job, range.as_deref())?,
    };
    if resume_from > 0 && fetched.status == 200 {
        return Err(EngineError::RangeUnsupported(
            "server ignored sequential resume Range".into(),
        ));
    }
    if fetched.status != 200 && fetched.status != 206 {
        return Err(EngineError::Failed(format!("HTTP {}", fetched.status)));
    }
    if fetched.content_encoding {
        if resume_from > 0 || fetched.status == 206 {
            return Err(EngineError::RangeUnsupported(
                "server returned Content-Encoding on byte range".into(),
            ));
        }
        return Err(EngineError::Failed(
            "server returned unexpected Content-Encoding".into(),
        ));
    }
    if fetched.status == 206 {
        require_content_range_start(fetched.content_range.as_deref(), resume_from)?;
        require_content_range_total(fetched.content_range.as_deref(), job.total)?;
        if resume_from > 0 {
            require_response_identity(job, &fetched)?;
        }
    }
    // A sequential transfer must contain the remaining entity, not merely a
    // server-capped range. Content-Length alone only describes that fragment.
    let head = request_method(job).eq_ignore_ascii_case("HEAD");
    let complete_range_total = if fetched.status == 206 && !head {
        let (start, end, total) = fetched
            .content_range
            .as_deref()
            .and_then(parse_content_range)
            .and_then(|(start, end, total)| total.map(|total| (start, end, total)))
            .ok_or_else(|| EngineError::Failed("sequential Content-Range total missing".into()))?;
        if end + 1 != total {
            return Err(EngineError::Failed(
                "incomplete sequential Content-Range".into(),
            ));
        }
        if fetched
            .content_length
            .is_some_and(|length| length != total - start)
        {
            return Err(EngineError::Failed(
                "Content-Range response length mismatch".into(),
            ));
        }
        Some(total)
    } else {
        None
    };
    // Only the response may describe its own size.  `job.total` can be a stale
    // caller-supplied expected size or a `bytes=0-0` probe result, so it is trusted
    // only for a 206, where `require_content_range_total` above already proved the
    // server agrees with it.  A HEAD response carries an entity Content-Length but
    // no body at all, so it is never length-checked here.  The method must be read
    // through `request_method`, which trims and allowlists exactly what goes on the
    // wire: a job JSON carrying `" Head"` sends HEAD yet would fail this test
    // against the raw `job.method` and reintroduce the very "expected N, got 0"
    // failure this exemption exists to remove.
    let expected_downloaded = if head {
        None
    } else {
        complete_range_total.or_else(|| {
            fetched
                .content_length
                .map(|length| resume_from.saturating_add(length))
        })
    };
    // An unbounded GET can still be an ordinary file. Verify the FLV header on
    // the actual response, without opening another connection to the stream.
    let inspect_flv = allow_stream_recording
        && request_method(job) == "GET"
        && fetched.status == 200
        && expected_downloaded.is_none()
        && !fetched.accept_ranges
        && resume_from == 0;
    let mut prefix = Vec::new();
    let mut recording = false;
    let mut reader = fetched.body;
    let mut file = if resume_from > 0 {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&job.output)
            .map_err(|err| EngineError::Failed(err.to_string()))?
    } else {
        File::create(&job.output).map_err(|err| EngineError::Failed(err.to_string()))?
    };
    if resume_from > 0 {
        file.set_len(resume_from)
            .map_err(|err| EngineError::Failed(err.to_string()))?;
        file.seek(SeekFrom::Start(resume_from))
            .map_err(|err| EngineError::Failed(err.to_string()))?;
    }
    let mut buffer = vec![0u8; 64 * 1024];
    let mut downloaded = resume_from;
    let mut rate = TransferRate::new(resume_from);
    let mut last_progress = Instant::now();
    let mut last_control = Instant::now() - Duration::from_millis(50);
    let transfer = (|| -> Result<(), EngineError> {
        loop {
            // 与分段路径一致：按时间检查控制，避免短网络读取反复打开同一控制文件。
            if last_control.elapsed() >= Duration::from_millis(50) {
                last_control = Instant::now();
                if recording && crate::task_control::read_word(&job.control) == "finish" {
                    break;
                }
                check_job_control(job)?;
            }
            let count = match reader.read(&mut buffer) {
                Ok(count) => count,
                Err(err) => {
                    check_job_control(job)?;
                    return Err(EngineError::Failed(err.to_string()));
                }
            };
            if count == 0 {
                break;
            }
            if expected_downloaded.is_some_and(|end| count as u64 > end.saturating_sub(downloaded))
            {
                return Err(EngineError::Failed(
                    "response body exceeds expected length".into(),
                ));
            }
            crate::net_policy::consume(count, || check_job_control(job))?;
            file.write_all(&buffer[..count])
                .map_err(|err| EngineError::Failed(err.to_string()))?;
            downloaded += count as u64;
            if inspect_flv && prefix.len() < 9 {
                prefix.extend_from_slice(&buffer[..count.min(9 - prefix.len())]);
                if prefix.len() == 9
                    && prefix.starts_with(b"FLV\x01")
                    && prefix[4] & !5 == 0
                    && prefix[4] != 0
                    && u32::from_be_bytes(prefix[5..9].try_into().unwrap_or_default()) >= 9
                {
                    recording = true;
                    write_progress(&job.progress, downloaded, 0, 0.0, "recording");
                }
            }
            if last_progress.elapsed() >= Duration::from_millis(200) {
                write_progress(
                    &job.progress,
                    downloaded,
                    expected_downloaded.unwrap_or(0),
                    rate.sample(downloaded) as f64,
                    if recording {
                        "recording"
                    } else {
                        "downloading"
                    },
                );
                last_progress = Instant::now();
            }
        }
        check_job_control(job)?;
        Ok(())
    })();
    file.flush()
        .map_err(|err| EngineError::Failed(err.to_string()))?;
    drop(file);
    if recording && crate::task_control::read_word(&job.control) == "finish" {
        // A finish request may interrupt a blocked read. Publish only whole FLV tags.
        downloaded = finish_flv_file(&job.output)?;
    } else {
        transfer?;
        if recording {
            downloaded = finish_flv_file(&job.output)?;
        }
    }
    if let Some(expected) = expected_downloaded {
        if downloaded != expected {
            return Err(EngineError::Failed(format!(
                "response body length mismatch: expected {expected}, got {downloaded}"
            )));
        }
    }
    write_progress(
        &job.progress,
        downloaded,
        downloaded,
        0.0,
        if recording { "recorded" } else { "done" },
    );
    Ok(())
}

pub(crate) const FLV_NO_COMPLETE_MEDIA_TAGS: &str = "尚未收到完整的 FLV 音视频标签";

pub(crate) fn finish_flv_file(path: &Path) -> Result<u64, EngineError> {
    let scan = || -> std::io::Result<u64> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let received = file.metadata()?.len();
        let mut reader = std::io::BufReader::new(file);
        let mut header = [0; 9];
        reader.read_exact(&mut header)?;
        if !header.starts_with(b"FLV\x01") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "FLV 文件头无效",
            ));
        }
        let data_offset = u64::from(u32::from_be_bytes([
            header[5], header[6], header[7], header[8],
        ]));
        let Some(first) = data_offset.checked_add(4) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "FLV 文件头无效",
            ));
        };
        if data_offset < 9 || first > received {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "FLV 文件头无效",
            ));
        }
        reader.seek(SeekFrom::Start(first))?;
        let mut end = first;
        let mut has_media = false;
        while received.saturating_sub(end) >= 15 {
            let mut tag = [0; 11];
            reader.read_exact(&mut tag)?;
            let len = u32::from_be_bytes([0, tag[1], tag[2], tag[3]]);
            let Some(next) = end
                .checked_add(u64::from(len))
                .and_then(|value| value.checked_add(15))
            else {
                break;
            };
            if next > received {
                break;
            }
            reader.seek_relative(i64::from(len))?;
            let mut previous = [0; 4];
            reader.read_exact(&mut previous)?;
            if u32::from_be_bytes(previous) != len + 11 {
                break;
            }
            has_media |= matches!(tag[0] & 0x1f, 8 | 9) && len > 0;
            end = next;
        }
        if !has_media {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                FLV_NO_COMPLETE_MEDIA_TAGS,
            ));
        }
        reader.get_ref().set_len(end)?;
        Ok(end)
    };
    scan().map_err(|e| EngineError::Failed(e.to_string()))
}

#[derive(Default)]
struct WafCurlCache {
    entries: HashMap<String, Instant>,
}

impl WafCurlCache {
    fn contains_at(&mut self, origin: &str, now: Instant) -> bool {
        if origin.is_empty() {
            return false;
        }
        let Some(&recorded) = self.entries.get(origin) else {
            return false;
        };
        if now.saturating_duration_since(recorded) >= WAF_CURL_CACHE_TTL {
            self.entries.remove(origin);
            return false;
        }
        true
    }

    fn record_at(&mut self, origin: String, now: Instant) {
        if origin.is_empty() {
            return;
        }
        self.entries
            .retain(|_, recorded| now.saturating_duration_since(*recorded) < WAF_CURL_CACHE_TTL);
        if !self.entries.contains_key(&origin) && self.entries.len() >= WAF_CURL_CACHE_MAX_ENTRIES {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, recorded)| **recorded)
                .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(origin, now);
    }

    fn invalidate(&mut self, origin: &str) {
        if !origin.is_empty() {
            self.entries.remove(origin);
        }
    }
}

fn waf_curl_cache() -> &'static Mutex<WafCurlCache> {
    static CACHE: std::sync::OnceLock<Mutex<WafCurlCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(WafCurlCache::default()))
}

fn waf_curl_cache_hit(origin: &str) -> bool {
    waf_curl_cache()
        .lock()
        .ok()
        .is_some_and(|mut cache| cache.contains_at(origin, Instant::now()))
}

fn waf_curl_cache_record(origin: String) {
    if let Ok(mut cache) = waf_curl_cache().lock() {
        cache.record_at(origin, Instant::now());
    }
}

fn waf_curl_cache_invalidate(origin: &str) {
    if let Ok(mut cache) = waf_curl_cache().lock() {
        cache.invalidate(origin);
    }
}

fn curl_low_speed_args(throttled: bool) -> &'static [&'static str] {
    if throttled {
        &[]
    } else {
        &["--speed-time", "30", "--speed-limit", "1024"]
    }
}

fn curl_cached_direct_status(status: u16) -> bool {
    matches!(
        status,
        200..=399 | 401 | 404 | 410 | 429 | 451 | 500..=599
    )
}

fn curl_cached_evict_status(status: u16) -> bool {
    matches!(status, 401 | 404 | 410 | 451)
}

fn fetch(job: &Job, range: Option<&str>) -> Result<FetchResult, EngineError> {
    let initial_proxy = resolve_job_proxy(job, &job.url);
    let _network = set_media_network_scope(Some(entry_network_scope(&job.url, &initial_proxy)));
    let mut prepared = job.clone();
    prepared.proxy = initial_proxy.clone();
    apply_browser_profile(&mut prepared.headers);
    let origin = http_origin(&job.url).unwrap_or_default();
    let mut tried_curl = false;
    if !proxy_needs_curl(&initial_proxy) && !origin.is_empty() && waf_curl_cache_hit(&origin) {
        match fetch_curl_follow(&prepared, range) {
            Some(Ok(fetched)) if curl_cached_direct_status(fetched.status) => {
                if curl_cached_evict_status(fetched.status) {
                    waf_curl_cache_invalidate(&origin);
                }
                return Ok(fetched);
            }
            Some(Ok(_)) => {
                tried_curl = true;
                waf_curl_cache_invalidate(&origin);
            }
            Some(Err(error @ (EngineError::Pause | EngineError::Cancel))) => return Err(error),
            Some(Err(_)) | None => {
                waf_curl_cache_invalidate(&origin);
            }
        }
    }
    let first = fetch_follow(&prepared, range)?;
    if first.status != 403 || proxy_needs_curl(&initial_proxy) || tried_curl {
        return Ok(first);
    }
    match fetch_curl_follow(&prepared, range) {
        Some(Ok(via_curl)) => {
            if (200..400).contains(&via_curl.status) && !origin.is_empty() {
                waf_curl_cache_record(origin);
            }
            Ok(via_curl)
        }
        Some(Err(error @ (EngineError::Pause | EngineError::Cancel))) => Err(error),
        Some(Err(_)) | None => Ok(first),
    }
}

fn is_tls_handshake_error(url: &str, error: &EngineError) -> bool {
    if !url
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("https://")
    {
        return false;
    }
    let EngineError::Failed(message) = error else {
        return false;
    };
    if let Some(code) = message
        .strip_prefix("WinHttpSendRequest ")
        .and_then(|rest| rest.trim().parse::<u32>().ok())
    {
        return matches!(code, 12030 | 12037..=12062 | 12152 | 12157 | 12175);
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("handshake")
        || lower.contains("certificate")
        || lower.contains("secure")
}

fn fetch_browser_first(job: &Job, range: Option<&str>) -> Result<FetchResult, EngineError> {
    let initial_proxy = resolve_job_proxy(job, &job.url);
    let _network = set_media_network_scope(Some(entry_network_scope(&job.url, &initial_proxy)));
    let mut prepared = job.clone();
    prepared.proxy = initial_proxy.clone();
    apply_browser_profile(&mut prepared.headers);
    if proxy_needs_curl(&initial_proxy) {
        return fetch_follow(&prepared, range);
    }
    let origin = http_origin(&job.url).unwrap_or_default();
    let mut tried_curl = false;
    if !origin.is_empty() && waf_curl_cache_hit(&origin) {
        match fetch_curl_follow(&prepared, range) {
            Some(Ok(fetched)) if curl_cached_direct_status(fetched.status) => {
                if curl_cached_evict_status(fetched.status) {
                    waf_curl_cache_invalidate(&origin);
                }
                return Ok(fetched);
            }
            Some(Ok(_)) => {
                tried_curl = true;
                waf_curl_cache_invalidate(&origin);
            }
            Some(Err(error @ (EngineError::Pause | EngineError::Cancel))) => return Err(error),
            Some(Err(_)) | None => {
                waf_curl_cache_invalidate(&origin);
            }
        }
    }
    match fetch_follow(&prepared, range) {
        Ok(first) => {
            if !matches!(first.status, 403 | 429 | 503) || tried_curl {
                return Ok(first);
            }
            match fetch_curl_follow(&prepared, range) {
                Some(Ok(via_curl)) => {
                    if (200..400).contains(&via_curl.status) && !origin.is_empty() {
                        waf_curl_cache_record(origin);
                    }
                    Ok(via_curl)
                }
                Some(Err(error @ (EngineError::Pause | EngineError::Cancel))) => Err(error),
                Some(Err(_)) | None => Ok(first),
            }
        }
        Err(first_error) => {
            if matches!(first_error, EngineError::Pause | EngineError::Cancel)
                || tried_curl
                || !is_tls_handshake_error(&job.url, &first_error)
            {
                return Err(first_error);
            }
            match fetch_curl_follow(&prepared, range) {
                Some(Ok(via_curl)) => {
                    if (200..400).contains(&via_curl.status) && !origin.is_empty() {
                        waf_curl_cache_record(origin);
                    }
                    Ok(via_curl)
                }
                Some(Err(error @ (EngineError::Pause | EngineError::Cancel))) => Err(error),
                Some(Err(_)) | None => Err(first_error),
            }
        }
    }
}

#[cfg(windows)]
mod winhttp;

#[cfg(test)]
pub(crate) fn serve_redirect_test_responses(
    responses: Vec<String>,
) -> (String, thread::JoinHandle<Vec<String>>) {
    use std::io::BufRead;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        responses
            .into_iter()
            .map(|response| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                }
                socket.write_all(response.as_bytes()).unwrap();
                head
            })
            .collect()
    });
    (origin, server)
}

#[cfg(test)]
mod tests;
