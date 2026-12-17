//! Local Range media server for play-while-downloading and completed files.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;

const STREAM_CHUNK: usize = 64 * 1024;
const REQUEST_HEADER_LIMIT: usize = 16 * 1024;
const REQUEST_HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_MEDIA_CONNECTIONS: usize = 32;

// 播放、音轨、缩略图共享有限槽位；提前退出和线程异常也必须归还。
struct MediaConnectionSlot(Arc<AtomicUsize>);

impl MediaConnectionSlot {
    fn claim(active: &Arc<AtomicUsize>) -> Option<Self> {
        let claimed = active.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < MAX_MEDIA_CONNECTIONS).then_some(count + 1)
        });
        claimed.ok().map(|_| Self(Arc::clone(active)))
    }
}

impl Drop for MediaConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct MediaServer {
    inner: Arc<Mutex<MediaState>>,
    lan: Arc<AtomicBool>,
    port: u16,
}

impl Default for MediaServer {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MediaState::default())),
            lan: Arc::new(AtomicBool::new(false)),
            port: 0,
        }
    }
}

#[derive(Default)]
struct MediaState {
    mounts: Vec<(String, Mount)>,
}

#[derive(Clone)]
enum Mount {
    File(PathBuf, Arc<AtomicBool>),
    Downloading {
        dir: PathBuf,
        retain_cache: bool,
        revoked: Arc<AtomicBool>,
    },
    Growing {
        root: PathBuf,
        file: PathBuf,
        total: u64,
        published: Arc<Mutex<Option<PathBuf>>>,
        revoked: Arc<AtomicBool>,
    },
    Proxy(Arc<crate::media_proxy::MediaProxy>),
}

impl Mount {
    fn revoked(&self) -> &AtomicBool {
        match self {
            Self::Proxy(proxy) => &proxy.canceled,
            Self::Downloading { revoked, .. }
            | Self::Growing { revoked, .. }
            | Self::File(_, revoked) => revoked,
        }
    }

    fn revoke(&self) {
        self.revoked().store(true, Ordering::SeqCst);
    }
}

impl Drop for MediaState {
    fn drop(&mut self) {
        for (_, mount) in &self.mounts {
            mount.revoke();
        }
    }
}

impl MediaServer {
    pub fn start() -> Result<Self, String> {
        Self::bind("0.0.0.0:0")
    }

    pub fn start_local() -> Result<Self, String> {
        Self::bind("127.0.0.1:0")
    }

    fn bind(address: &str) -> Result<Self, String> {
        let listener = TcpListener::bind(address).map_err(|error| error.to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let addr = listener.local_addr().map_err(|error| error.to_string())?;
        let server = Self {
            inner: Arc::new(Mutex::new(MediaState::default())),
            lan: Arc::new(AtomicBool::new(false)),
            port: addr.port(),
        };
        let state = Arc::downgrade(&server.inner);
        let lan = Arc::clone(&server.lan);
        let active = Arc::new(AtomicUsize::new(0));
        let listen_port = addr.port();
        thread::spawn(move || loop {
            if state.strong_count() == 0 {
                break;
            }
            match listener.accept() {
                Ok((stream, peer)) => {
                    if !peer_allowed(peer.ip(), lan.load(Ordering::SeqCst)) {
                        continue;
                    }
                    let Some(slot) = MediaConnectionSlot::claim(&active) else {
                        continue;
                    };
                    let lifetime = Weak::clone(&state);
                    let _ = thread::Builder::new()
                        .name("media-client".into())
                        .spawn(move || {
                            let _slot = slot;
                            let _ = handle_client(stream, listen_port, &lifetime);
                        });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => break,
            }
        });
        Ok(server)
    }

    pub fn mount(&self, token: &str, path: PathBuf) {
        self.store(token, Mount::File(path, Arc::new(AtomicBool::new(false))));
    }

    pub fn mount_downloading(&self, token: &str, path: PathBuf) {
        self.store(
            token,
            Mount::Downloading {
                dir: path,
                retain_cache: false,
                revoked: Arc::new(AtomicBool::new(false)),
            },
        );
    }

    pub fn mount_growing(&self, token: &str, root: PathBuf, file: PathBuf, total: u64) {
        self.store(
            token,
            Mount::Growing {
                root,
                file,
                total,
                published: Arc::new(Mutex::new(None)),
                revoked: Arc::new(AtomicBool::new(false)),
            },
        );
    }

    pub(crate) fn mount_proxy(
        &self,
        token: &str,
        spec: crate::TaskSpec,
        replay: String,
    ) -> Result<(), String> {
        self.store(
            token,
            Mount::Proxy(Arc::new(crate::media_proxy::MediaProxy::new(spec, replay)?)),
        );
        Ok(())
    }

    pub(crate) fn complete_download(&self, root: &Path, file: &Path) -> bool {
        let Ok(mut state) = self.inner.lock() else {
            return true;
        };
        let mut retained = false;
        for (_, mount) in &mut state.mounts {
            match mount {
                Mount::Downloading {
                    dir, retain_cache, ..
                } if dir == root => {
                    *retain_cache = true;
                    retained = true;
                }
                Mount::Growing {
                    root: mounted,
                    published,
                    ..
                } if mounted == root => {
                    if let Ok(mut path) = published.lock() {
                        *path = Some(file.to_path_buf());
                    } else {
                        retained = true;
                    }
                }
                _ => {}
            }
        }
        retained
    }

    pub(crate) fn uses_download_cache(&self, root: &Path) -> bool {
        let Ok(state) = self.inner.lock() else {
            return true;
        };
        state.mounts.iter().any(|(_, mount)| match mount {
            Mount::Downloading { dir, .. } => dir == root,
            Mount::Growing {
                root: mounted,
                published,
                ..
            } => mounted == root && published.lock().map_or(true, |path| path.is_none()),
            _ => false,
        })
    }

    pub fn unmount(&self, token: &str) -> bool {
        self.take_mount(token).is_some()
    }

    /// Transfer cleanup of a completed segment cache to the releasing caller.
    pub(crate) fn release_download_cache(&self, token: &str) -> Option<PathBuf> {
        match self.take_mount(token)? {
            Mount::Downloading {
                dir,
                retain_cache: true,
                ..
            } => Some(dir),
            _ => None,
        }
    }

    fn take_mount(&self, token: &str) -> Option<Mount> {
        let mut state = self.inner.lock().ok()?;
        let index = state.mounts.iter().position(|(name, _)| name == token)?;
        let mount = state.mounts.remove(index).1;
        mount.revoke();
        Some(mount)
    }

    pub fn enable_lan(&self) {
        self.lan.store(true, Ordering::SeqCst);
    }

    pub fn url_for(&self, token: &str) -> String {
        format!("http://127.0.0.1:{}/media/{token}", self.port)
    }

    pub fn cast_url_for(&self, token: &str, host: &str) -> String {
        let suffix = self
            .inner
            .lock()
            .ok()
            .and_then(|state| {
                state
                    .mounts
                    .iter()
                    .find(|(name, _)| name == token)
                    .and_then(|(_, mount)| match mount {
                        Mount::File(path, _) => file_cast_name(path).map(|name| format!("/{name}")),
                        Mount::Downloading { .. } => Some("/preview.m3u8".into()),
                        Mount::Growing { .. } => None,
                        Mount::Proxy(proxy) => Some(format!("/{}", proxy.cast_name())),
                    })
            })
            .unwrap_or_default();
        format!("http://{host}:{}/media/{token}{suffix}", self.port)
    }

    #[cfg(test)]
    pub fn bound_port(&self) -> u16 {
        self.port
    }

    fn store(&self, token: &str, mount: Mount) {
        if token.trim().is_empty() {
            return;
        }
        if let Ok(mut state) = self.inner.lock() {
            state.mounts.retain(|(name, mount)| {
                if name == token {
                    mount.revoke();
                    false
                } else {
                    true
                }
            });
            if state.mounts.len() >= 64 {
                state.mounts.remove(0).1.revoke();
            }
            state.mounts.push((token.to_string(), mount));
        }
    }
}

pub fn random_mount_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .expect("operating system randomness unavailable for playback token");
    let mut out = String::from("m");
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 谁能连我的本地媒体服务器。回环永远放行（界面和 presenter 自己走这条）。
/// 局域网成员只有一条判据：**对端在不在我某块网卡的网段上**，规则与
/// `cast::is_lan_ipv4` 共用一份，不另写一套"私有地址"清单——那样热点段
/// 100.64/10 上的电视会连不上，而换台机器又会漏掉别的段。
fn peer_allowed(ip: IpAddr, lan: bool) -> bool {
    match ip {
        IpAddr::V4(addr) if addr.is_loopback() => true,
        IpAddr::V6(addr) if addr.is_loopback() => true,
        IpAddr::V4(addr) if lan => crate::cast::is_lan_ipv4(addr),
        // IPv4-mapped 的 v6（::ffff:a.b.c.d）在 socket 层就是那个 v4 地址，
        // 必须先归一化再判，否则换个写法就绕过局域网检查。
        IpAddr::V6(addr) if lan => addr.to_ipv4_mapped().is_some_and(crate::cast::is_lan_ipv4),
        _ => false,
    }
}

fn read_request_headers(stream: &mut TcpStream) -> Result<String, String> {
    stream
        .set_nonblocking(false)
        .map_err(|error| error.to_string())?;
    let deadline = std::time::Instant::now() + REQUEST_HEADER_TIMEOUT;
    let mut request = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    while request.len() < REQUEST_HEADER_LIMIT {
        let remaining_time = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining_time.is_zero() {
            return Err("media request headers timed out".into());
        }
        stream
            .set_read_timeout(Some(remaining_time))
            .map_err(|error| error.to_string())?;
        let remaining = REQUEST_HEADER_LIMIT - request.len();
        let read_len = buf.len().min(remaining);
        let count = match stream.read(&mut buf[..read_len]) {
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("media request headers timed out".into());
            }
            Err(error) => return Err(error.to_string()),
        };
        if count == 0 {
            return Err("media request closed before headers completed".into());
        }
        request.extend_from_slice(&buf[..count]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&request[..index + 4]).into_owned());
        }
    }
    Err(format!(
        "media request headers exceed {REQUEST_HEADER_LIMIT} bytes"
    ))
}

fn handle_client(
    mut stream: TcpStream,
    port: u16,
    lifetime: &Weak<Mutex<MediaState>>,
) -> Result<(), String> {
    stream
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(|error| error.to_string())?;
    let peer = stream.peer_addr().ok().map(|addr| addr.ip());
    let request = read_request_headers(&mut stream)?;
    let mut words = request
        .lines()
        .next()
        .unwrap_or("")
        .split_ascii_whitespace();
    let method = words.next().unwrap_or("");
    if !matches!(method, "GET" | "HEAD") {
        return write_status(&mut stream, 405, b"method not allowed", false);
    }
    let head = method == "HEAD";
    let target = words.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    let tvbox = path.starts_with("/tvbox/");
    let rest = path
        .strip_prefix("/tvbox/")
        .or_else(|| path.strip_prefix("/media/"))
        .unwrap_or("");
    let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
    let mount = lifetime.upgrade().and_then(|owner| {
        let state = owner.lock().ok()?;
        resolve_mount(&state.mounts, token).cloned()
    });
    let Some(mount) = mount else {
        return write_status(&mut stream, 404, b"not found", head);
    };
    if tvbox {
        let advertised = advertise_host(peer, port);
        let location = format!("http://{advertised}/media/{token}");
        let body = format!(
            "{{\"url\":\"{}\",\"title\":\"{}\"}}",
            json_escape(&location),
            json_escape(token)
        );
        return write_response(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            body.as_bytes(),
            head,
        );
    }
    let file_path = match &mount {
        Mount::Proxy(proxy) => {
            return proxy.serve(stream, &request, sub, &format!("/media/{token}"));
        }
        Mount::Growing {
            root,
            file,
            total,
            published,
            revoked,
        } => {
            if !sub.is_empty() {
                return write_status(&mut stream, 404, b"not found", head);
            }
            return serve_growing_file(
                &mut stream,
                &request,
                root,
                file,
                *total,
                published,
                lifetime,
                revoked,
            );
        }
        Mount::File(path, _) => {
            if !sub.is_empty() && file_cast_name(path).as_deref() != Some(sub) {
                write_status(&mut stream, 404, b"not found", head)?;
                return Ok(());
            }
            path.clone()
        }
        Mount::Downloading { dir, revoked, .. } => {
            let name = if sub.is_empty() { "preview.m3u8" } else { sub };
            let Some(file) = safe_join(dir, name) else {
                return write_status(&mut stream, 404, b"not found", head);
            };
            let playlist = matches!(
                name,
                "preview.m3u8"
                    | "preview-video.m3u8"
                    | "audio/local.m3u8"
                    | "audio/preview-audio.m3u8"
            );
            let fragment = name.starts_with("segments/")
                || name.starts_with("audio/segments/")
                || ((name.starts_with("seg-") || name.starts_with("audio/seg-"))
                    && (name.ends_with(".m4s") || name.ends_with("-init.mp4")))
                || matches!(name, "init.mp4" | "audio/init.mp4");
            if !playlist && !fragment {
                return write_status(&mut stream, 404, b"not found", head);
            }
            if fragment && !crate::media::preview::is_ready(dir, name) {
                if thumbnail_request(&request) {
                    return write_status(
                        &mut stream,
                        503,
                        b"thumbnail segment not downloaded",
                        head,
                    );
                }
                crate::media::preview::request_priority(dir, name)?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
                while !crate::media::preview::is_ready(dir, name) {
                    if lifetime.strong_count() == 0
                        || revoked.load(Ordering::SeqCst)
                        || peer_disconnected(&stream)
                    {
                        return write_status(&mut stream, 503, b"segment wait interrupted", head);
                    }
                    let control = std::fs::read_to_string(dir.join("control")).unwrap_or_default();
                    if !dir.is_dir()
                        || control.trim() != "run"
                        || std::time::Instant::now() >= deadline
                    {
                        return write_status(
                            &mut stream,
                            503,
                            b"segment not ready; resume download and retry",
                            head,
                        );
                    }
                    thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            // 白名单以外的任务配置、请求凭据和进度文件不能经播放地址读取。
            if !file.is_file()
                || !file
                    .canonicalize()
                    .ok()
                    .zip(dir.canonicalize().ok())
                    .is_some_and(|(file, root)| file.starts_with(root))
            {
                return write_status(&mut stream, 404, b"not found", head);
            }
            file
        }
    };
    serve_file(&mut stream, &request, &file_path, lifetime, mount.revoked())
}

fn advertise_host(peer: Option<IpAddr>, port: u16) -> String {
    match peer {
        Some(IpAddr::V4(ip)) if ip.is_loopback() => format!("127.0.0.1:{port}"),
        Some(IpAddr::V6(ip)) if ip.is_loopback() => format!("127.0.0.1:{port}"),
        Some(IpAddr::V4(peer)) => crate::cast::routed_lan_ipv4(peer)
            .or_else(crate::cast::preferred_lan_ipv4)
            .map(|ip| format!("{ip}:{port}"))
            .unwrap_or_else(|| format!("127.0.0.1:{port}")),
        Some(IpAddr::V6(_)) => crate::cast::preferred_lan_ipv4()
            .map(|ip| format!("{ip}:{port}"))
            .unwrap_or_else(|| format!("127.0.0.1:{port}")),
        None => format!("127.0.0.1:{port}"),
    }
}

fn json_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

fn resolve_mount<'a>(mounts: &'a [(String, Mount)], token: &str) -> Option<&'a Mount> {
    mounts
        .iter()
        .find(|(name, _)| name == token)
        .map(|(_, mount)| mount)
}

fn safe_join(dir: &Path, sub: &str) -> Option<PathBuf> {
    if sub.is_empty()
        || sub.contains(':')
        || sub.split(['/', '\\']).any(|part| {
            part.is_empty()
                || part.ends_with(['.', ' '])
                || hls_client::request_validation::reserved_dos_device_name(part)
        })
        || Path::new(sub).is_absolute()
    {
        return None;
    }
    Some(dir.join(sub))
}

fn range_header(request: &str) -> Option<&str> {
    request.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.trim().eq_ignore_ascii_case("range") {
            return None;
        }
        let (unit, range) = value.trim().split_once('=')?;
        unit.trim()
            .eq_ignore_ascii_case("bytes")
            .then_some(range.trim())
    })
}

fn thumbnail_request(request: &str) -> bool {
    request.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("x-hls-thumbnail") && value.trim() == "1"
        })
    })
}

fn serve_file(
    stream: &mut TcpStream,
    request: &str,
    file_path: &Path,
    lifetime: &Weak<Mutex<MediaState>>,
    revoked: &AtomicBool,
) -> Result<(), String> {
    let mut file = File::open(file_path).map_err(|error| error.to_string())?;
    let total = file.metadata().map_err(|error| error.to_string())?.len();
    let content_type = content_type(file_path);
    let range = range_header(request);
    let head = request.starts_with("HEAD ");
    let (header, start, length) = if let Some(range) = range {
        let Some((start, end)) = parse_range(range, total) else {
            return write_status(stream, 416, b"range not satisfiable", head);
        };
        let length = end - start + 1;
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
        );
        (header, start, length)
    } else {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
        );
        (header, 0, total)
    };
    stream
        .write_all(header.as_bytes())
        .map_err(|error| error.to_string())?;
    if head {
        return Ok(());
    }
    stream_bytes(stream, &mut file, start, length, lifetime, revoked)
}

fn downloaded_range_end(root: &Path, start: u64, total: u64) -> Option<u64> {
    let checkpoint = crate::range_cache::load_in(root)?;
    if checkpoint.total != Some(total) {
        return None;
    }
    checkpoint.ranges.iter().find_map(|&(first, last)| {
        (first <= start && start <= last && last < total).then_some(last)
    })
}

fn peer_disconnected(stream: &TcpStream) -> bool {
    let mut probe = [0u8; 1];
    let _ = stream.set_nonblocking(true);
    let closed = match stream.peek(&mut probe) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) =>
        {
            false
        }
        Err(_) => true,
    };
    let _ = stream.set_nonblocking(false);
    closed
}

#[allow(clippy::too_many_arguments)]
fn serve_growing_file(
    stream: &mut TcpStream,
    request: &str,
    root: &Path,
    path: &Path,
    total: u64,
    published: &Mutex<Option<PathBuf>>,
    lifetime: &Weak<Mutex<MediaState>>,
    revoked: &Arc<AtomicBool>,
) -> Result<(), String> {
    let head = request.starts_with("HEAD ");
    let range = range_header(request);
    let Some((start, end)) = range
        .map(|range| parse_range(range, total))
        .unwrap_or_else(|| total.checked_sub(1).map(|end| (0, end)))
    else {
        return write_status(stream, 416, b"range not satisfiable", head);
    };
    let status = if range.is_some() { 206 } else { 200 };
    let length = end - start + 1;
    let mut cursor = start;
    let mut headers_sent = false;
    'serve: loop {
        if lifetime.strong_count() == 0 || revoked.load(Ordering::SeqCst) {
            return Err("media server stopped".into());
        }
        let completed = published.lock().map_err(|_| "media source lock")?.clone();
        let source = completed.as_deref().unwrap_or(path);
        if completed.is_some() && !source.is_file() {
            if !headers_sent {
                return write_status(stream, 404, b"published file not found", head);
            }
            return Err("published file no longer exists".into());
        }
        let available = if !source.is_file() {
            None
        } else if completed.is_some() {
            total.checked_sub(1)
        } else {
            downloaded_range_end(root, cursor, total)
        };
        if head {
            if !headers_sent {
                let content_range = if range.is_some() {
                    format!("Content-Range: bytes {start}-{end}/{total}\r\n")
                } else {
                    String::new()
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} {}\r\n{content_range}Content-Length: {length}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    if status == 206 { "Partial Content" } else { "OK" }
                )
                .map_err(|error| error.to_string())?;
            }
            return Ok(());
        } else if let Some(available_end) = available {
            // Open only for the ready slice (and before sending 200/206 headers)
            // so Windows never holds a file handle across wait loops and missing
            // files never emit misleading 200/206 headers followed by 0-byte EOF.
            let mut file = match File::open(source) {
                Ok(file) => file,
                // Publishing can rename the payload before Core records the final path.
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && completed.is_none()
                        && root.is_dir() =>
                {
                    if peer_disconnected(stream) {
                        return Ok(());
                    }
                    thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            };
            if !headers_sent {
                let content_range = if range.is_some() {
                    format!("Content-Range: bytes {start}-{end}/{total}\r\n")
                } else {
                    String::new()
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} {}\r\n{content_range}Content-Length: {length}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    if status == 206 { "Partial Content" } else { "OK" }
                )
                .map_err(|error| error.to_string())?;
                headers_sent = true;
            }
            let count = (available_end.min(end) - cursor + 1).min(1024 * 1024);
            stream_bytes(stream, &mut file, cursor, count, lifetime, revoked)?;
            drop(file);
            cursor += count;
            if cursor > end {
                return Ok(());
            }
        } else {
            if published.lock().map_err(|_| "media source lock")?.is_some() {
                continue;
            }
            if thumbnail_request(request) {
                if !headers_sent {
                    return write_status(stream, 503, b"thumbnail range not downloaded", head);
                }
                return Err("thumbnail reached undownloaded bytes".into());
            }
            {
                // Publication waits for an in-flight priority write before cache cleanup.
                let completed = published.lock().map_err(|_| "media source lock")?;
                if completed.is_some() {
                    continue;
                }
                crate::media::preview::request_byte_priority(root, cursor)?;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
            while !path.is_file() || downloaded_range_end(root, cursor, total).is_none() {
                if published.lock().map_err(|_| "media source lock")?.is_some() {
                    continue 'serve;
                }
                let control = std::fs::read_to_string(root.join("control")).unwrap_or_default();
                if lifetime.strong_count() == 0
                    || revoked.load(Ordering::SeqCst)
                    || peer_disconnected(stream)
                    || control.trim() != "run"
                    || std::time::Instant::now() >= deadline
                {
                    // Completion publishes the new source before removing control/checkpoints.
                    if published.lock().map_err(|_| "media source lock")?.is_some() {
                        continue 'serve;
                    }
                    if !headers_sent {
                        return write_status(
                            stream,
                            503,
                            b"range not ready; resume download and retry",
                            head,
                        );
                    }
                    return Err("requested download range is not ready".into());
                }
                thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

fn stream_bytes(
    stream: &mut TcpStream,
    file: &mut File,
    start: u64,
    length: u64,
    lifetime: &Weak<Mutex<MediaState>>,
    revoked: &AtomicBool,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(start))
        .map_err(|error| error.to_string())?;
    let mut remaining = length;
    let mut buf = vec![0u8; STREAM_CHUNK];
    while remaining > 0 {
        if lifetime.strong_count() == 0 || revoked.load(Ordering::SeqCst) {
            return Err("media server stopped".into());
        }
        let want = buf.len().min(remaining as usize);
        let read = file
            .read(&mut buf[..want])
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return Err("media file ended before the advertised byte range".into());
        }
        write_all_within(stream, &buf[..read], WRITE_TIMEOUT).map_err(|error| error.to_string())?;
        remaining -= read as u64;
    }
    Ok(())
}

/// Writes `buf` within `limit` in total. A blocking send with a timeout may
/// return after a partial write (Linux does when a non-reading peer's receive
/// queue is compacted and briefly reopens its window), so `write_all` alone
/// could keep a stalled client's slot for many timeout periods per chunk.
/// The whole chunk now has one budget, which is also what one blocking send
/// with `SO_SNDTIMEO` gives on Windows.
fn write_all_within(
    stream: &mut TcpStream,
    mut buf: &[u8],
    limit: std::time::Duration,
) -> std::io::Result<()> {
    let started = std::time::Instant::now();
    let result = (|| {
        while !buf.is_empty() {
            let left = limit
                .checked_sub(started.elapsed())
                .filter(|left| !left.is_zero())
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "media client stalled")
                })?;
            stream.set_write_timeout(Some(left))?;
            match stream.write(buf) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(count) => buf = &buf[count..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })();
    // 头部与状态写入仍按整连接的写超时。
    let restored = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    result.and(restored)
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",
        "mp4" | "m4s" | "m4a" | "m4v" => "video/mp4",
        "ts" => "video/mp2t",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn file_cast_name(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?;
    if extension.is_empty()
        || extension.len() > 12
        || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!("file.{extension}"))
}

fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let (start, end) = header.trim().split_once('-')?;
    if !start
        .bytes()
        .chain(end.bytes())
        .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let last = total - 1;
    let (start, end) = if start.is_empty() {
        let suffix = end.parse::<u64>().ok()?;
        (total.saturating_sub(suffix.min(total)), last)
    } else if end.is_empty() {
        (start.parse().ok()?, last)
    } else {
        (start.parse().ok()?, end.parse::<u64>().ok()?.min(last))
    };
    (start <= end && start <= last).then_some((start, end))
}

fn write_status(
    stream: &mut TcpStream,
    status: u16,
    body: &[u8],
    head: bool,
) -> Result<(), String> {
    write_response(stream, status, "text/plain; charset=utf-8", body, head)
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    head: bool,
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        _ => "",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .map_err(|error| error.to_string())?;
    if head {
        return Ok(());
    }
    stream.write_all(body).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;
