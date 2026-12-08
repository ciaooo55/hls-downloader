//! FTP / FTPS single-stream download with version-checked SIZE+MDTM+REST resume.
//!
//! Data connections are passive (EPSV, PASV for IPv4) by default. When the
//! server refuses passive mode or its passive port cannot be reached, the
//! transfer falls back to active mode (EPRT, PORT for IPv4) and remembers
//! that for the rest of the transfer, so segmented helpers go active directly.
//! FTPS active mode uses the same client-side data TLS as passive mode.

use crate::proxy_tunnel::Proxy;
use std::cell::Cell;
use std::io::{Read, Seek, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct FtpSocket<'a> {
    stream: TcpStream,
    control: &'a FtpControl<'a>,
}

impl<'a> FtpSocket<'a> {
    fn new(stream: TcpStream, control: &'a FtpControl<'a>) -> Result<Self, String> {
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|error| error.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_millis(100)))
            .map_err(|error| error.to_string())?;
        Ok(Self { stream, control })
    }

    fn io<T>(
        &mut self,
        mut operation: impl FnMut(&mut TcpStream) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let started = Instant::now();
        loop {
            self.control.check().map_err(std::io::Error::other)?;
            match operation(&mut self.stream) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) && started.elapsed() < Duration::from_secs(30) => {}
                result => return result,
            }
        }
    }
}

impl Read for FtpSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // 轮询超时在 TCP 层内部续等，不能传给 Schannel 破坏握手/记录读取状态。
        self.io(|stream| stream.read(buf))
    }
}

impl Write for FtpSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.io(|stream| stream.write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.control.check().map_err(std::io::Error::other)?;
        self.stream.flush()
    }
}

enum Conn<'a> {
    Plain(FtpSocket<'a>),
    #[cfg(windows)]
    Tls(
        Box<schannel::tls_stream::TlsStream<FtpSocket<'a>>>,
        schannel::schannel_cred::SchannelCred,
    ),
}

impl Read for Conn<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            #[cfg(windows)]
            Self::Tls(stream, _) => stream.read(buf),
        }
    }
}

impl<'a> Conn<'a> {
    fn ftp_socket(&self) -> &FtpSocket<'a> {
        match self {
            Self::Plain(stream) => stream,
            #[cfg(windows)]
            Self::Tls(stream, _) => stream.get_ref(),
        }
    }

    fn socket(&self) -> &TcpStream {
        &self.ftp_socket().stream
    }

    fn peer_addr(&self) -> Result<std::net::SocketAddr, String> {
        self.socket().peer_addr().map_err(|error| error.to_string())
    }

    fn local_addr(&self) -> Result<std::net::SocketAddr, String> {
        self.socket()
            .local_addr()
            .map_err(|error| error.to_string())
    }

    fn secure_data(&self, stream: FtpSocket<'a>, host: &str) -> Result<Self, String> {
        #[cfg(windows)]
        if let Self::Tls(_, credentials) = self {
            let control = stream.control;
            control.poll()?;
            // FTPS 服务器可能要求数据连接恢复控制连接的 TLS 会话；必须复用凭据句柄。
            let tls = schannel::tls_stream::Builder::new()
                .domain(host)
                .connect(credentials.clone(), stream)
                .map_err(|error| {
                    if let Err(stopped) = control.poll() {
                        return stopped;
                    }
                    format!("FTPS data TLS handshake failed: {error:?}")
                })?;
            control.poll()?;
            return Ok(Self::Tls(Box::new(tls), credentials.clone()));
        }
        let _ = (stream, host);
        Err("FTPS control connection is not TLS".into())
    }
}

impl Write for Conn<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            #[cfg(windows)]
            Self::Tls(stream, _) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            #[cfg(windows)]
            Self::Tls(stream, _) => stream.flush(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct FtpTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub path: String,
    pub tls: bool,
}

impl std::fmt::Debug for FtpTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtpTarget")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"***")
            .field("path", &self.path)
            .field("tls", &self.tls)
            .finish()
    }
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Clone, Debug)]
struct ResumeState {
    version: u32,
    host: String,
    port: u16,
    user: String,
    path: String,
    tls: bool,
    total: u64,
    modified: String,
}

/// Single-connection checkpoint: `offset` bytes of `resource` were synced to disk
/// before this record was written, so bytes past it are untrusted.
#[derive(serde::Serialize, serde::Deserialize)]
struct SingleCheckpoint {
    resource: ResumeState,
    offset: u64,
}

const CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);

/// Syncs the payload, then atomically records how much of it is durable.
fn save_single_checkpoint(
    file: &std::fs::File,
    path: &Path,
    resource: &ResumeState,
    offset: u64,
) -> Result<(), String> {
    file.sync_data().map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(&SingleCheckpoint {
        resource: resource.clone(),
        offset,
    })
    .map_err(|error| error.to_string())?;
    let tmp = path.with_extension("json.tmp");
    let mut out = std::fs::File::create(&tmp).map_err(|error| error.to_string())?;
    out.write_all(&bytes)
        .and_then(|()| out.sync_all())
        .map_err(|error| error.to_string())?;
    drop(out);
    crate::atomic_replace::replace_file(&tmp, path).map_err(|error| error.to_string())
}

pub fn parse_ftp_url(url: &str) -> Result<FtpTarget, String> {
    if !ftp_wire_ok(url) {
        return Err("FTP 地址不能包含控制字符".into());
    }
    let lower = url.to_ascii_lowercase();
    let tls = lower.starts_with("ftps://");
    if !tls && !lower.starts_with("ftp://") {
        return Err("not an FTP URL".into());
    }
    let (_, rest) = url.split_once("://").ok_or("not an FTP URL")?;
    let auth = crate::net_policy::parse_url_authority(url).ok_or("FTP host or port invalid")?;
    if auth.raw_hostport.contains(['?', '#', '@'])
        || auth.host.contains(['?', '#', '@'])
        || auth.host.is_empty()
        || !ftp_wire_ok(&auth.host)
    {
        return Err("FTP host invalid".into());
    }
    let userinfo = auth.userinfo.unwrap_or("anonymous:");
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let user = percent_decode(user)?;
    let password = percent_decode(password)?;
    let default_port = if tls { 990 } else { 21 };
    let port = auth.port.unwrap_or(default_port);
    let user = if user.is_empty() {
        "anonymous".to_string()
    } else {
        user
    };
    let raw_path = rest.split_once('/').map_or("", |(_, p)| p);
    let path = format!("/{}", percent_decode(raw_path.trim_start_matches('/'))?);
    if !ftp_wire_ok(&user) || !ftp_wire_ok(&password) || !ftp_wire_ok(&path) {
        return Err("FTP 地址不能包含控制字符".into());
    }
    Ok(FtpTarget {
        host: auth.host,
        port,
        user,
        password,
        path,
        tls,
    })
}

fn percent_decode(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("FTP URL percent escape is incomplete".into());
            }
            if !bytes[index + 1..index + 3]
                .iter()
                .all(u8::is_ascii_hexdigit)
            {
                return Err("FTP URL percent escape is invalid".into());
            }
            index += 3;
            continue;
        }
        index += 1;
    }
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| "FTP URL percent-decoded value is not valid UTF-8".to_string())
}

fn ftp_wire_ok(value: &str) -> bool {
    !value.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0'))
}

#[derive(Debug)]
struct FtpControl<'a> {
    proxy: Option<&'a Proxy>,
    path: &'a Path,
    reason: Cell<crate::http_engine::Control>,
    checked: Cell<Instant>,
}

impl FtpControl<'_> {
    fn check(&self) -> Result<(), String> {
        if self.checked.get().elapsed() >= Duration::from_millis(100) {
            self.poll()?;
        }
        self.stopped()
    }

    fn poll(&self) -> Result<(), String> {
        if self.reason.get() == crate::http_engine::Control::Run {
            self.reason.set(crate::http_engine::read_control(self.path));
            self.checked.set(Instant::now());
        }
        self.stopped()
    }

    fn stopped(&self) -> Result<(), String> {
        match self.reason.get() {
            crate::http_engine::Control::Run => Ok(()),
            crate::http_engine::Control::Pause => Err("paused".into()),
            crate::http_engine::Control::Cancel => Err("canceled".into()),
        }
    }
}

/// Single-connection FTP download (the engine calls [`download_ftp_with`]).
#[cfg(test)]
pub fn download_ftp(url: &str, output: &Path, control: &Path, resume: bool) -> Result<u64, String> {
    download_ftp_with(url, output, control, resume, 1)
}

/// FTP download with up to `connections` parallel REST segments (see
/// [`transfer_segmented`]); `1` keeps the single-connection transfer.
#[cfg(test)]
pub fn download_ftp_with(
    url: &str,
    output: &Path,
    control: &Path,
    resume: bool,
    connections: usize,
) -> Result<u64, String> {
    download_ftp_routed(url, output, control, resume, connections, "")
}

pub(crate) fn download_ftp_routed(
    url: &str,
    output: &Path,
    control: &Path,
    resume: bool,
    connections: usize,
    route: &str,
) -> Result<u64, String> {
    let target = parse_ftp_url(url)?;
    let allowed = crate::net_policy::active_allowed_hosts();
    if !allowed.trim().is_empty() && !crate::net_policy::url_allowed(url, &allowed) {
        return Err("下载地址不在允许的域名范围内".into());
    }
    let mut control = FtpControl {
        proxy: None,
        path: control,
        reason: Cell::new(crate::http_engine::Control::Run),
        checked: Cell::new(Instant::now()),
    };
    control.poll()?;
    let effective_route = crate::net_policy::resolve_context_proxy(url, route);
    let proxy = Proxy::resolve(&effective_route, url, || control.check())?;
    control.proxy = proxy.as_ref();
    // 直连遇到被动模式被拒/不可达时切到主动模式，后续连接沿用。
    let active = std::sync::atomic::AtomicBool::new(false);
    let result = match transfer_ftp(
        &target,
        output,
        &control,
        resume,
        connections.max(1),
        &active,
    ) {
        // 服务器声明了 REST STREAM 却在无任何已落盘续传数据时拒绝首个分段：回落单连接（从头下载）。
        Err(error) if error == SEGMENTED_FALLBACK => {
            control.poll()?;
            if output.with_extension(SEGMENT_STATE_EXTENSION).exists() {
                Err("FTPS segmented resume failed before data transfer".into())
            } else {
                transfer_ftp(&target, output, &control, false, 1, &active)
            }
        }
        other => other,
    };
    control.poll()?;
    result
}

fn connect_tcp_interruptible<A>(
    addr: A,
    timeout: Duration,
    control: &FtpControl<'_>,
) -> Result<TcpStream, String>
where
    A: tokio::net::ToSocketAddrs + Send + 'static,
{
    control.check()?;
    let rt = crate::proxy_tunnel::runtime()?;
    let stream = if tokio::runtime::Handle::try_current().is_err() {
        rt.block_on(async {
            let mut poll = tokio::time::interval(Duration::from_millis(100));
            let deadline = tokio::time::sleep(timeout);
            let connect = tokio::net::TcpStream::connect(addr);
            tokio::pin!(deadline, connect);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut deadline => return Err("FTP connection timed out".to_string()),
                    _ = poll.tick() => control.check()?,
                    res = &mut connect => return res.map_err(|error| error.to_string()),
                }
            }
        })?
    } else {
        let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let abort_task = std::sync::Arc::clone(&abort);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        rt.spawn(async move {
            let mut poll = tokio::time::interval(Duration::from_millis(50));
            let deadline = tokio::time::sleep(timeout);
            let connect = tokio::net::TcpStream::connect(addr);
            tokio::pin!(deadline, connect);
            let out = loop {
                tokio::select! {
                    biased;
                    _ = &mut deadline => break Err("FTP connection timed out".to_string()),
                    _ = poll.tick() => {
                        if abort_task.load(std::sync::atomic::Ordering::Acquire) {
                            return;
                        }
                    }
                    res = &mut connect => break res.map_err(|error| error.to_string()),
                }
            };
            let _ = tx.send(out);
        });
        let started = Instant::now();
        loop {
            if let Err(err) = control.check() {
                abort.store(true, std::sync::atomic::Ordering::Release);
                return Err(err);
            }
            if started.elapsed() >= timeout {
                abort.store(true, std::sync::atomic::Ordering::Release);
                return Err("FTP connection timed out".into());
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(res) => break res?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("FTP connection aborted".into());
                }
            }
        }
    };
    let std_stream = stream.into_std().map_err(|error| error.to_string())?;
    std_stream
        .set_nonblocking(false)
        .map_err(|error| error.to_string())?;
    Ok(std_stream)
}

/// Connects, upgrades to TLS when requested, logs in and selects binary mode.
fn open_session<'a>(target: &FtpTarget, control: &'a FtpControl<'a>) -> Result<Conn<'a>, String> {
    let implicit = target.tls && target.port == 990;
    control.check()?;
    let raw = match control.proxy {
        Some(proxy) => proxy.connect_blocking(&target.host, target.port, || control.check())?,
        None => {
            if let Ok(ip) = target.host.parse::<std::net::IpAddr>() {
                connect_tcp_interruptible(
                    std::net::SocketAddr::new(ip, target.port),
                    DATA_CONNECT_TIMEOUT,
                    control,
                )?
            } else {
                connect_tcp_interruptible(
                    (target.host.clone(), target.port),
                    DATA_CONNECT_TIMEOUT,
                    control,
                )?
            }
        }
    };
    let raw = FtpSocket::new(raw, control)?;
    let mut ctrl = if implicit {
        wrap_tls(raw, &target.host)?
    } else {
        Conn::Plain(raw)
    };
    let reply = read_reply(&mut ctrl)?;
    require_reply_code(&reply, &[220], "server greeting")?;
    if target.tls && !implicit {
        let reply = command(&mut ctrl, "AUTH TLS")?;
        require_reply_code(&reply, &[234], "AUTH TLS")?;
        ctrl = wrap_tls(take_plain(ctrl)?, &target.host)?;
    }
    if target.tls {
        let reply = command(&mut ctrl, "PBSZ 0")?;
        require_reply_code(&reply, &[200], "PBSZ")?;
        let reply = command(&mut ctrl, "PROT P")?;
        require_reply_code(&reply, &[200], "PROT")?;
    }
    let reply = command(&mut ctrl, &format!("USER {}", target.user))?;
    match reply_code(&reply) {
        Some(230) => {}
        Some(331) => {
            let reply = command(&mut ctrl, &format!("PASS {}", target.password))?;
            require_reply_code(&reply, &[230], "PASS")?;
        }
        _ => require_reply_code(&reply, &[230, 331], "USER")?,
    }
    let reply = command(&mut ctrl, "TYPE I")?;
    require_reply_code(&reply, &[200], "TYPE I")?;
    Ok(ctrl)
}

/// How long to wait for a passive connect or an active-mode accept.
const DATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// A data connection that is ready (passive) or will be opened by the
/// server after `RETR` (active). Call [`DataChannel::establish`] after the
/// `RETR` preliminary reply.
enum DataChannel<'a> {
    Passive(FtpSocket<'a>),
    Active {
        listener: std::net::TcpListener,
        server_ip: std::net::IpAddr,
        control: &'a FtpControl<'a>,
    },
}

impl<'a> DataChannel<'a> {
    fn establish(self) -> Result<FtpSocket<'a>, String> {
        match self {
            Self::Passive(socket) => Ok(socket),
            Self::Active {
                listener,
                server_ip,
                control,
            } => {
                let started = Instant::now();
                loop {
                    control.check()?;
                    match listener.accept() {
                        // 只接受控制连接对端发起的数据连接，防止端口被第三方抢占。
                        Ok((stream, from)) if from.ip() == server_ip => {
                            stream
                                .set_nonblocking(false)
                                .map_err(|error| error.to_string())?;
                            return FtpSocket::new(stream, control);
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if started.elapsed() >= DATA_CONNECT_TIMEOUT {
                                return Err("FTP active mode: server did not connect".into());
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                }
            }
        }
    }
}

/// Why passive setup failed: `Refused` permits the active-mode fallback,
/// `Fatal` (malformed replies, login/closing errors, pause/cancel) does not.
enum PassiveError {
    Refused(String),
    Fatal(String),
}

impl From<String> for PassiveError {
    fn from(value: String) -> Self {
        Self::Fatal(value)
    }
}

/// Negative replies that mean "passive mode is not available here".
fn passive_refused(reply: &str) -> bool {
    matches!(
        reply_code(reply),
        Some(425 | 450 | 500 | 501 | 502 | 504 | 520..=529 | 550)
    )
}

/// Opens a data channel: passive first, active once passive was refused or
/// unreachable. `active` is shared by every connection of one transfer.
fn open_data<'a>(
    ctrl: &mut Conn<'a>,
    host: &str,
    control: &'a FtpControl<'a>,
    active: &std::sync::atomic::AtomicBool,
) -> Result<DataChannel<'a>, String> {
    use std::sync::atomic::Ordering;
    if !active.load(Ordering::SeqCst) {
        match open_passive_data(ctrl, host, control) {
            Ok(socket) => return Ok(DataChannel::Passive(socket)),
            Err(PassiveError::Fatal(error)) => return Err(error),
            Err(PassiveError::Refused(reason)) if reason == "paused" || reason == "canceled" => {
                return Err(reason);
            }
            Err(PassiveError::Refused(reason)) if control.proxy.is_some() => {
                return Err(format!("FTP 代理传输需要被动模式：{reason}"));
            }
            Err(PassiveError::Refused(reason)) => {
                control.check()?;
                active.store(true, Ordering::SeqCst);
                return open_active_data(ctrl, control)
                    .map_err(|error| format!("{reason}; active mode failed: {error}"));
            }
        }
    }
    open_active_data(ctrl, control)
}

/// Negotiates a passive data connection (EPSV, PASV only as the IPv4
/// fallback for an unsupported EPSV) and connects to the control peer.
fn open_passive_data<'a>(
    ctrl: &mut Conn<'a>,
    host: &str,
    control: &'a FtpControl<'a>,
) -> Result<FtpSocket<'a>, PassiveError> {
    let peer = ctrl.peer_addr()?;
    let epsv = match command(ctrl, "EPSV") {
        Ok(reply) => reply,
        Err(err) => {
            if let Err(stop) = control.stopped() {
                return Err(PassiveError::Fatal(stop));
            }
            return Err(PassiveError::Fatal(err));
        }
    };
    if let Err(stop) = control.check() {
        return Err(PassiveError::Fatal(stop));
    }
    // Only an unsupported command on IPv4 authorizes PASV. A malformed
    // success or a transient/permission error must not start another path.
    let pasv_allowed = if control.proxy.is_some() {
        host.parse::<std::net::Ipv6Addr>().is_err()
    } else {
        peer.is_ipv4()
    };
    let data_port = if pasv_allowed && matches!(reply_code(&epsv), Some(500 | 501 | 502 | 504)) {
        let pasv = match command(ctrl, "PASV") {
            Ok(reply) => reply,
            Err(err) => {
                if let Err(stop) = control.stopped() {
                    return Err(PassiveError::Fatal(stop));
                }
                return Err(PassiveError::Fatal(err));
            }
        };
        if let Err(stop) = control.check() {
            return Err(PassiveError::Fatal(stop));
        }
        if passive_refused(&pasv) {
            return Err(PassiveError::Refused(format!(
                "PASV refused: {}",
                pasv.trim()
            )));
        }
        require_reply_code(&pasv, &[227], "PASV")?;
        parse_pasv_port(&pasv)?
    } else {
        if passive_refused(&epsv) {
            return Err(PassiveError::Refused(format!(
                "EPSV refused: {}",
                epsv.trim()
            )));
        }
        require_reply_code(&epsv, &[229], "EPSV")?;
        parse_epsv_port(&epsv)?
    };
    // Both passive modes use the control peer, never a server-advertised host.
    let data_addr = std::net::SocketAddr::new(peer.ip(), data_port);
    control.check().map_err(PassiveError::Fatal)?;
    let data_raw = match control.proxy {
        Some(proxy) => match proxy.connect_blocking(host, data_port, || control.check()) {
            Ok(stream) => stream,
            Err(err) => {
                if let Err(stop) = control.stopped() {
                    return Err(PassiveError::Fatal(stop));
                }
                return Err(PassiveError::Fatal(err));
            }
        },
        None => match connect_tcp_interruptible(data_addr, DATA_CONNECT_TIMEOUT, control) {
            Ok(stream) => stream,
            Err(err) if err == "paused" || err == "canceled" => {
                return Err(PassiveError::Fatal(err));
            }
            Err(err) => {
                if let Err(stop) = control.check() {
                    return Err(PassiveError::Fatal(stop));
                }
                return Err(PassiveError::Refused(format!(
                    "passive connect failed: {err}"
                )));
            }
        },
    };
    control.check().map_err(PassiveError::Fatal)?;
    Ok(FtpSocket::new(data_raw, control)?)
}

/// Listens on the control connection's local address and announces it with
/// EPRT (PORT for IPv4 servers that do not implement EPRT).
fn open_active_data<'a>(
    ctrl: &mut Conn<'a>,
    control: &'a FtpControl<'a>,
) -> Result<DataChannel<'a>, String> {
    control.check()?;
    let local = ctrl.local_addr()?;
    let server_ip = ctrl.peer_addr()?.ip();
    let listener = std::net::TcpListener::bind((local.ip(), 0))
        .map_err(|error| format!("FTP active mode listen failed: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let port = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    let (family, ip) = match local.ip() {
        std::net::IpAddr::V4(ip) => (1, ip.to_string()),
        std::net::IpAddr::V6(ip) => (2, ip.to_string()),
    };
    let eprt = command(ctrl, &format!("EPRT |{family}|{ip}|{port}|"))?;
    match (reply_code(&eprt), local.ip()) {
        (Some(200), _) => {}
        (Some(500 | 502), std::net::IpAddr::V4(ip)) => {
            let [a, b, c, d] = ip.octets();
            let reply = command(
                ctrl,
                &format!("PORT {a},{b},{c},{d},{},{}", port >> 8, port & 0xff),
            )?;
            require_reply_code(&reply, &[200], "PORT")?;
        }
        _ => require_reply_code(&eprt, &[200], "EPRT")?,
    }
    Ok(DataChannel::Active {
        listener,
        server_ip,
        control,
    })
}

fn transfer_ftp(
    target: &FtpTarget,
    output: &Path,
    control: &FtpControl<'_>,
    resume: bool,
    connections: usize,
    active: &std::sync::atomic::AtomicBool,
) -> Result<u64, String> {
    let progress = output.with_extension("progress.json");
    let mut ctrl = open_session(target, control)?;
    let size_reply = command(&mut ctrl, &format!("SIZE {}", target.path))?;
    let remote_size = if reply_code(&size_reply) == Some(213) {
        size_reply
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse().ok())
    } else {
        None
    };
    let size = remote_size.unwrap_or(0);
    let modified_reply = command(&mut ctrl, &format!("MDTM {}", target.path))?;
    let modified = if reply_code(&modified_reply) == Some(213) {
        modified_reply.split_whitespace().nth(1).filter(|value| {
            let (seconds, fraction) = value.split_once('.').unwrap_or((value, "0"));
            seconds.len() == 14
                && seconds.bytes().all(|byte| byte.is_ascii_digit())
                && !fraction.is_empty()
                && fraction.bytes().all(|byte| byte.is_ascii_digit())
        })
    } else {
        None
    };
    let state_path = output.with_extension("ftp-state.json");
    let state = modified.filter(|_| size > 0).map(|modified| ResumeState {
        version: 1,
        host: target.host.to_ascii_lowercase(),
        port: target.port,
        user: target.user.clone(),
        path: target.path.clone(),
        tls: target.tls,
        total: size,
        modified: modified.to_string(),
    });
    // 多连接：FTP/FTPS、已知 SIZE+MDTM（资源身份可校验）、文件足够大且服务器在 FEAT 中声明
    // REST STREAM 时，按 REST 偏移分段并行；否则保持原单连接路径。FTPS 的每个辅助连接各自完成
    // 控制通道 TLS（独立凭据），数据通道复用本连接的会话。
    if segmented_eligible(connections, remote_size, state.is_some()) {
        if let Some(state) = state.clone() {
            if server_supports_rest_stream(&mut ctrl)? {
                return transfer_segmented(
                    target,
                    output,
                    ctrl,
                    state,
                    connections,
                    active,
                    resume,
                );
            }
        }
    }
    let saved = std::fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SingleCheckpoint>(&bytes).ok());
    // A matching length alone cannot distinguish a replaced remote file. Missing
    // or invalid metadata must never authorize appending to existing bytes. The
    // checkpoint offset, not the file length, says how many bytes were synced.
    let output_len = std::fs::metadata(output)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let mut resume_from = match (&saved, &state) {
        (Some(saved), Some(state))
            if resume && saved.resource == *state && saved.offset <= output_len =>
        {
            saved.offset
        }
        _ => 0,
    };
    if resume_from >= size {
        resume_from = 0;
    }
    let data_channel = open_data(&mut ctrl, &target.host, control, active)?;
    // REST 必须紧挨 RETR；中间发送 EPSV/PASV 会让部分服务器取消续传偏移。
    if resume_from > 0 {
        let reply = command(&mut ctrl, &format!("REST {resume_from}"))?;
        match reply_code(&reply) {
            Some(350) => {}
            Some(500 | 501 | 502 | 504) => resume_from = 0,
            _ => require_reply_code(&reply, &[350], "REST")?,
        }
    }
    // 服务器在收到 RETR 后才启动数据通道 TLS；先握手会让客户端与服务器互相等待。
    let reply = command(&mut ctrl, &format!("RETR {}", target.path))?;
    require_reply_code(&reply, &[125, 150], "RETR")?;
    // 主动模式下服务器在 RETR 之后才连入；FTPS 数据 TLS 两种模式都由客户端发起。
    let data_raw = data_channel.establish()?;
    let mut data = if target.tls {
        ctrl.secure_data(data_raw, &target.host)?
    } else {
        Conn::Plain(data_raw)
    };
    control.poll()?;
    let mut file = if resume_from > 0 {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(output)
            .map_err(|error| error.to_string())?;
        file.set_len(resume_from)
            .and_then(|()| file.seek(std::io::SeekFrom::Start(resume_from)))
            .map_err(|error| error.to_string())?;
        file
    } else {
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::File::create(output).map_err(|error| error.to_string())?
    };
    // Persist identity only after the output has been opened/truncated. Otherwise
    // a failed fresh transfer could incorrectly label old bytes as the new file.
    control.check()?;
    if let Some(state) = &state {
        save_single_checkpoint(&file, &state_path, state, resume_from)?;
    } else if state_path.exists() {
        std::fs::remove_file(&state_path).map_err(|error| error.to_string())?;
    }
    // 单连接写入后，旧的分段完成表不再描述该文件。
    let _ = std::fs::remove_file(output.with_extension(SEGMENT_STATE_EXTENSION));
    // 数据留在调用线程，直接沿用任务/队列/全局限速上下文。
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = resume_from;
    let mut rate = crate::http_engine::TransferRate::new(downloaded);
    let mut last_progress = Instant::now();
    crate::http_engine::write_progress(&progress, downloaded, size, 0.0, "downloading");
    let mut checkpointed = downloaded;
    let mut last_checkpoint = Instant::now();
    let transfer = (|| -> Result<(), String> {
        loop {
            control.check()?;
            // 多读至多一个字节来确认 SIZE 边界；超出的响应必须在落盘前拒绝。
            let limit = remote_size.map_or(buf.len(), |size| {
                size.saturating_sub(downloaded)
                    .saturating_add(1)
                    .min(buf.len() as u64) as usize
            });
            let count = data
                .read(&mut buf[..limit])
                .map_err(|error| error.to_string())?;
            control.check()?;
            if count == 0 {
                break;
            }
            let received = downloaded
                .checked_add(count as u64)
                .ok_or("FTP transfer length overflow")?;
            if remote_size.is_some_and(|size| received > size) {
                return Err(format!(
                    "FTP transfer exceeds declared size: expected {size}, received at least {received}"
                ));
            }
            crate::net_policy::consume(count, || control.check())?;
            control.check()?;
            file.write_all(&buf[..count])
                .map_err(|error| error.to_string())?;
            downloaded = received;
            if let Some(state) = &state {
                if downloaded - checkpointed >= CHECKPOINT_BYTES
                    || last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL
                {
                    save_single_checkpoint(&file, &state_path, state, downloaded)?;
                    checkpointed = downloaded;
                    last_checkpoint = Instant::now();
                }
            }
            if last_progress.elapsed() >= PROGRESS_INTERVAL {
                let speed = rate.sample(downloaded) as f64;
                crate::http_engine::write_progress(
                    &progress,
                    downloaded,
                    size,
                    speed,
                    "downloading",
                );
                last_progress = Instant::now();
            }
        }
        if remote_size.is_some_and(|size| downloaded != size) {
            return Err(format!(
                "FTP transfer size mismatch: expected {size}, received {downloaded}"
            ));
        }
        Ok(())
    })();
    if let Err(error) = transfer {
        if let Some(state) = &state {
            if downloaded > checkpointed {
                let _ = save_single_checkpoint(&file, &state_path, state, downloaded);
            }
        }
        return Err(error);
    }
    let final_speed = rate.sample(downloaded) as f64;
    crate::http_engine::write_progress(&progress, downloaded, size, final_speed, "downloading");
    drop(data);
    file.sync_all().map_err(|error| error.to_string())?;
    control.check()?;
    let reply = read_reply(&mut ctrl)?;
    require_reply_code(&reply, &[226, 250], "transfer completion")?;
    control.poll()?;
    let _ = std::fs::remove_file(state_path);
    Ok(downloaded)
}

// ---------------------------------------------------------------------------
// Multi-connection (segmented) transfer
// ---------------------------------------------------------------------------

/// Files smaller than this always use one connection.
const SEGMENTED_MIN_BYTES: u64 = 4 * 1024 * 1024;
const SEGMENT_MIN_BYTES: u64 = 1024 * 1024;
const SEGMENT_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Upper bound of parallel FTP connections per task.
pub(crate) const MAX_FTP_CONNECTIONS: usize = 8;
const SEGMENT_STATE_EXTENSION: &str = "ftp-ranges.json";
/// Internal marker: the server rejected REST on the first segment.
const SEGMENTED_FALLBACK: &str = "ftp segmented transfer unavailable: REST rejected";
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// Completed byte ranges of a segmented transfer, bound to the remote
/// resource identity (host/port/user/path/size/MDTM).
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
struct SegmentState {
    version: u32,
    resource: ResumeState,
    /// Inclusive `[start, end]` ranges that were synced to disk before they
    /// were recorded here.
    done: Vec<(u64, u64)>,
}

/// Whether a transfer may try the segmented path (REST STREAM is checked
/// afterwards on the live connection). Applies to FTP and FTPS alike.
fn segmented_eligible(connections: usize, remote_size: Option<u64>, has_identity: bool) -> bool {
    connections > 1 && has_identity && remote_size.is_some_and(|size| size >= SEGMENTED_MIN_BYTES)
}

fn server_supports_rest_stream(ctrl: &mut Conn<'_>) -> Result<bool, String> {
    let reply = command(ctrl, "FEAT")?;
    Ok(reply_code(&reply) == Some(211)
        && reply
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("REST STREAM")))
}

fn normalize_segments(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|(start, end)| end >= start);
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1.saturating_add(1) {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

/// Splits `[0, size)` minus `done` into segments of at most `segment` bytes.
fn pending_segments(size: u64, done: &[(u64, u64)], segment: u64) -> Vec<(u64, u64)> {
    let mut gaps = Vec::new();
    let mut cursor = 0u64;
    for &(start, end) in done {
        if start > cursor {
            gaps.push((cursor, start - 1));
        }
        cursor = cursor.max(end.saturating_add(1));
    }
    if cursor < size {
        gaps.push((cursor, size - 1));
    }
    let segment = segment.max(1);
    let mut out = Vec::new();
    for (start, end) in gaps {
        let mut at = start;
        while at <= end {
            let last = at.saturating_add(segment - 1).min(end);
            out.push((at, last));
            if last == u64::MAX {
                break;
            }
            at = last + 1;
        }
    }
    out
}

fn segment_length(size: u64, connections: usize) -> u64 {
    (size / (connections.max(1) as u64 * 4)).clamp(SEGMENT_MIN_BYTES, SEGMENT_MAX_BYTES)
}

struct SegmentShared<'p> {
    queue: std::sync::Mutex<std::collections::VecDeque<(u64, u64)>>,
    in_flight: std::sync::atomic::AtomicUsize,
    done: std::sync::Mutex<Vec<(u64, u64)>>,
    downloaded: std::sync::atomic::AtomicU64,
    stop: std::sync::atomic::AtomicBool,
    fatal: std::sync::Mutex<Option<String>>,
    progress_at: std::sync::Mutex<Instant>,
    size: u64,
    output: &'p Path,
    progress: std::path::PathBuf,
    state_path: std::path::PathBuf,
    resource: ResumeState,
    /// Data connection mode shared with the primary (see [`open_data`]).
    active: &'p std::sync::atomic::AtomicBool,
}

impl SegmentShared<'_> {
    fn claim(&self) -> Option<Option<(u64, u64)>> {
        use std::sync::atomic::Ordering;
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(range) = queue.pop_front() {
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            return Some(Some(range));
        }
        if self.in_flight.load(Ordering::SeqCst) == 0 {
            return None;
        }
        // Another connection still owns a segment that may come back.
        Some(None)
    }

    fn release(&self, remaining: Option<(u64, u64)>) {
        use std::sync::atomic::Ordering;
        if let Some(range) = remaining {
            self.queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push_front(range);
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Records a synced range and rewrites the completion map atomically.
    fn record(&self, start: u64, end: u64) -> Result<(), String> {
        let mut done = self.done.lock().unwrap_or_else(|error| error.into_inner());
        let mut next = done.clone();
        next.push((start, end));
        let next = normalize_segments(next);
        write_segment_state(
            &self.state_path,
            &SegmentState {
                version: 1,
                resource: self.resource.clone(),
                done: next.clone(),
            },
        )?;
        *done = next;
        Ok(())
    }

    fn add_progress(&self, count: u64) {
        use std::sync::atomic::Ordering;
        let total = self.downloaded.fetch_add(count, Ordering::SeqCst) + count;
        let mut at = self
            .progress_at
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if at.elapsed() >= PROGRESS_INTERVAL {
            *at = Instant::now();
            drop(at);
            crate::http_engine::write_progress(
                &self.progress,
                total,
                self.size,
                0.0,
                "downloading",
            );
        }
    }
}

fn write_segment_state(path: &Path, state: &SegmentState) -> Result<(), String> {
    let bytes = serde_json::to_vec(state).map_err(|error| error.to_string())?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    {
        let mut file = std::fs::File::create(&tmp).map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
    }
    crate::atomic_replace::replace_file(&tmp, path).map_err(|error| error.to_string())
}

/// After closing a data connection before the server finished sending,
/// drain its transfer reply (226, 426 or 451, sometimes two) by sending NOOP
/// and reading until the NOOP's 200 arrives.
fn resync_after_abort(ctrl: &mut Conn<'_>) -> Result<(), String> {
    ctrl.write_all(b"NOOP\r\n")
        .map_err(|error| error.to_string())?;
    for _ in 0..4 {
        let reply = read_reply(ctrl)?;
        match reply_code(&reply) {
            Some(200) => return Ok(()),
            Some(226 | 250 | 425 | 426 | 450 | 451) => continue,
            _ => return Err(format!("FTP control resync failed: {}", reply.trim())),
        }
    }
    Err("FTP control resync failed".into())
}

#[derive(Debug, PartialEq)]
enum SegmentError {
    RestRejected,
    /// The FTPS data channel of a segment could not be secured (for example a
    /// server that demands TLS session reuse the client cannot provide).
    DataTls(String),
    Failed(String),
}

/// What the primary connection's outcome means for the whole transfer.
/// `Err(SEGMENTED_FALLBACK)` asks the caller to retry with one connection.
fn segmented_outcome(
    primary: Result<(), SegmentError>,
    done: &[(u64, u64)],
    started_this_run: bool,
) -> Result<(), String> {
    let nothing_recorded = done.is_empty() || done.iter().all(|(start, end)| start > end);
    match primary {
        Ok(()) => Ok(()),
        Err(SegmentError::RestRejected) if nothing_recorded => Err(SEGMENTED_FALLBACK.into()),
        Err(SegmentError::RestRejected) => {
            Err("FTP server rejected REST for a segmented resume".into())
        }
        Err(SegmentError::DataTls(error)) if error == "paused" || error == "canceled" => Err(error),
        // 仅当本次运行尚未启动任何分段且磁盘上没有任何已登记的续传范围时，首个分段的
        // 数据通道 TLS 握手失败（如服务器要求不支持的会话复用）才回落单连接从头下载；
        // 若已有前次或本次落盘范围，绝不能删除检查点或截断已下载数据。
        Err(SegmentError::DataTls(_)) if !started_this_run && nothing_recorded => {
            Err(SEGMENTED_FALLBACK.into())
        }
        // 已有分段成功或磁盘存在待续传范围时：按可恢复传输错误处理，保留检查点供下次续传。
        Err(SegmentError::DataTls(error)) => Err(format!("FTPS data TLS failed: {error}")),
        Err(SegmentError::Failed(error)) => Err(error),
    }
}

impl From<String> for SegmentError {
    fn from(value: String) -> Self {
        Self::Failed(value)
    }
}

/// Downloads `[start, end]` over one data connection of `ctrl`. Returns the
/// first byte not yet written (so a partial segment can still be recorded).
#[allow(clippy::too_many_arguments)]
fn fetch_segment<'a>(
    ctrl: &mut Conn<'a>,
    target: &FtpTarget,
    control: &'a FtpControl<'a>,
    file: &mut std::fs::File,
    shared: &SegmentShared<'_>,
    start: u64,
    end: u64,
    on_started: &mut dyn FnMut(),
) -> (u64, Result<(), SegmentError>) {
    use std::io::{Seek, SeekFrom};
    use std::sync::atomic::Ordering;
    let mut cursor = start;
    let result = (|| -> Result<(), SegmentError> {
        let data_channel = open_data(ctrl, &target.host, control, shared.active)?;
        // REST 必须紧挨 RETR；被拒绝即视为服务器不支持分段。
        let reply = command(ctrl, &format!("REST {start}"))?;
        if reply_code(&reply) != Some(350) {
            drop(data_channel);
            return Err(SegmentError::RestRejected);
        }
        let reply = command(ctrl, &format!("RETR {}", target.path))?;
        require_reply_code(&reply, &[125, 150], "RETR")?;
        let data_raw = data_channel.establish()?;
        // FTPS：服务器在 RETR 之后才启动数据通道 TLS；数据连接复用本控制连接的凭据/会话。
        // 握手成功后才算分段已启动，主连接据此决定是否开辅助连接。
        let mut data = if target.tls {
            match ctrl.secure_data(data_raw, &target.host) {
                Ok(conn) => conn,
                Err(error) => {
                    if let Err(stopped) = control.poll() {
                        return Err(SegmentError::Failed(stopped));
                    }
                    if error == "paused" || error == "canceled" {
                        return Err(SegmentError::Failed(error));
                    }
                    return Err(SegmentError::DataTls(error));
                }
            }
        } else {
            Conn::Plain(data_raw)
        };
        on_started();
        file.seek(SeekFrom::Start(start))
            .map_err(|error| error.to_string())?;
        let to_eof = end + 1 == shared.size;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            control.check()?;
            if shared.stop.load(Ordering::SeqCst) {
                return Err(SegmentError::Failed("ftp segment stopped".into()));
            }
            let remaining = (end + 1).saturating_sub(cursor);
            if remaining == 0 && !to_eof {
                break;
            }
            // 末段多读一个字节确认 SIZE 边界；超出的数据在落盘前拒绝。
            let limit = (remaining + u64::from(to_eof)).min(buf.len() as u64) as usize;
            let count = data
                .read(&mut buf[..limit])
                .map_err(|error| error.to_string())?;
            control.check()?;
            if count == 0 {
                if to_eof && cursor == shared.size {
                    break;
                }
                return Err(SegmentError::Failed(format!(
                    "FTP segment truncated: expected bytes {start}-{end}, received up to {cursor}"
                )));
            }
            if cursor + count as u64 > end + 1 {
                let message = format!(
                    "FTP transfer exceeds declared size: expected {}, received at least {}",
                    shared.size,
                    cursor + count as u64
                );
                let mut fatal = shared
                    .fatal
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if fatal.is_none() {
                    *fatal = Some(message.clone());
                }
                shared.stop.store(true, Ordering::SeqCst);
                return Err(SegmentError::Failed(message));
            }
            crate::net_policy::consume(count, || control.check())?;
            control.check()?;
            file.write_all(&buf[..count])
                .map_err(|error| error.to_string())?;
            cursor += count as u64;
            shared.add_progress(count as u64);
        }
        drop(data);
        if to_eof {
            let reply = read_reply(ctrl)?;
            require_reply_code(&reply, &[226, 250], "transfer completion")?;
        } else {
            resync_after_abort(ctrl)?;
        }
        Ok(())
    })();
    (cursor, result)
}

/// One connection's loop: claim a segment, transfer it, sync and record what
/// was written (also on pause/error), put any unfinished tail back.
fn run_segment_worker<'a>(
    ctrl: &mut Conn<'a>,
    target: &FtpTarget,
    control: &'a FtpControl<'a>,
    shared: &SegmentShared<'_>,
    on_started: &mut dyn FnMut(),
) -> Result<(), SegmentError> {
    use std::sync::atomic::Ordering;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(shared.output)
        .map_err(|error| error.to_string())?;
    loop {
        control.check()?;
        if shared.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (start, end) = match shared.claim() {
            None => return Ok(()),
            Some(None) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Some(Some(range)) => range,
        };
        let (cursor, result) = fetch_segment(
            ctrl, target, control, &mut file, shared, start, end, on_started,
        );
        let to_eof = end + 1 == shared.size;
        let has_fatal = shared
            .fatal
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some();
        // 末段只有在收到完整 EOF 与 226/250 确认后才登记最后 1 字节，避免超长或异常中断被误记为已完成。
        let effective_cursor = if has_fatal {
            start
        } else if to_eof && result.is_err() && cursor > end {
            end
        } else {
            cursor
        };
        // 先同步数据再登记完成表，与 HTTP 检查点同一语义；暂停/失败时登记已写部分。
        let recorded = if effective_cursor > start {
            file.sync_data()
                .map_err(|error| error.to_string())
                .and_then(|_| shared.record(start, effective_cursor - 1))
        } else {
            Ok(())
        };
        let remaining = (effective_cursor <= end).then_some((effective_cursor, end));
        if let Err(error) = recorded {
            // 未登记的字节也要重下：整段放回。
            shared.release(Some((start, end)));
            return Err(SegmentError::Failed(error));
        }
        match result {
            Ok(()) => shared.release(remaining),
            Err(error) => {
                shared.release(remaining);
                return Err(error);
            }
        }
    }
}

/// Parallel REST-segmented download. The primary connection (already logged
/// in) runs on the calling thread; helper connections are opened only after
/// the primary's first `REST`+`RETR` was accepted, so a server that rejects
/// REST falls back to the single-connection transfer before anything else
/// connects. Helpers that cannot connect or fail leave their segment to the
/// remaining connections; the primary's error (pause/cancel/failure) ends the
/// transfer with every written range synced and recorded for resume.
fn transfer_segmented<'a>(
    target: &FtpTarget,
    output: &Path,
    mut ctrl: Conn<'a>,
    resource: ResumeState,
    connections: usize,
    active: &std::sync::atomic::AtomicBool,
    resume: bool,
) -> Result<u64, String> {
    use std::sync::atomic::Ordering;
    let control = ctrl.ftp_socket().control;
    let size = resource.total;
    let connections = connections.clamp(1, MAX_FTP_CONNECTIONS);
    let state_path = output.with_extension(SEGMENT_STATE_EXTENSION);
    let single_state = output.with_extension("ftp-state.json");
    let saved = std::fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SegmentState>(&bytes).ok())
        .filter(|_| resume)
        .filter(|saved| saved.version == 1 && saved.resource == resource)
        .filter(|_| std::fs::metadata(output).is_ok_and(|meta| meta.len() == size));
    let done = match saved {
        Some(saved) => normalize_segments(saved.done)
            .into_iter()
            .filter(|(_, end)| *end < size)
            .collect::<Vec<_>>(),
        None => {
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            control.check()?;
            let file = std::fs::File::create(output).map_err(|error| error.to_string())?;
            file.set_len(size).map_err(|error| error.to_string())?;
            drop(file);
            // 单连接续传状态描述的是“追加到文件末尾”；预分配后的文件不能再按它续传。
            let _ = std::fs::remove_file(&single_state);
            write_segment_state(
                &state_path,
                &SegmentState {
                    version: 1,
                    resource: resource.clone(),
                    done: Vec::new(),
                },
            )?;
            Vec::new()
        }
    };
    let already: u64 = done.iter().map(|(start, end)| end - start + 1).sum();
    let pending = pending_segments(size, &done, segment_length(size, connections));
    let shared = SegmentShared {
        queue: std::sync::Mutex::new(pending.into()),
        in_flight: std::sync::atomic::AtomicUsize::new(0),
        done: std::sync::Mutex::new(done),
        downloaded: std::sync::atomic::AtomicU64::new(already),
        stop: std::sync::atomic::AtomicBool::new(false),
        fatal: std::sync::Mutex::new(None),
        progress_at: std::sync::Mutex::new(Instant::now()),
        size,
        output,
        progress: output.with_extension("progress.json"),
        state_path: state_path.clone(),
        resource,
        active,
    };
    crate::http_engine::write_progress(&shared.progress, already, size, 0.0, "downloading");
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();
    let control_path = control.path;
    let proxy = control.proxy;
    let started_this_run = std::cell::Cell::new(false);
    let primary = std::thread::scope(|scope| {
        let mut spawned = false;
        let shared = &shared;
        let started_this_run = &started_this_run;
        let mut spawn_helpers = || {
            if spawned {
                return;
            }
            spawned = true;
            started_this_run.set(true);
            for _ in 1..connections {
                let throttle = throttle.clone();
                let net_policy = net_policy.clone();
                scope.spawn(move || {
                    crate::net_policy::with_network_policy(net_policy, || {
                        crate::net_policy::with_throttle_context(throttle, || {
                            let helper_control = FtpControl {
                                proxy,
                                path: control_path,
                                reason: Cell::new(crate::http_engine::Control::Run),
                                checked: Cell::new(Instant::now()),
                            };
                            if helper_control.poll().is_err() {
                                return;
                            }
                            // 连接数受限（421 等）或中途失败的辅助连接直接退出，分段由其余连接接手。
                            let Ok(mut helper) = open_session(target, &helper_control) else {
                                return;
                            };
                            let _ = run_segment_worker(
                                &mut helper,
                                target,
                                &helper_control,
                                shared,
                                &mut || {},
                            );
                        });
                    });
                });
            }
        };
        let result = run_segment_worker(&mut ctrl, target, control, shared, &mut spawn_helpers);
        if result.is_err() {
            shared.stop.store(true, Ordering::SeqCst);
        }
        result
    });
    let fatal = shared
        .fatal
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if let Some(error) = fatal {
        return Err(error);
    }
    control.poll()?;
    let done = shared
        .done
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let nothing_recorded = done.is_empty() || done.iter().all(|(start, end)| start > end);
    if let Err(error) = segmented_outcome(primary, &done, started_this_run.get()) {
        if error == SEGMENTED_FALLBACK && nothing_recorded {
            let _ = std::fs::remove_file(&state_path);
        }
        return Err(error);
    }
    control.check()?;
    if done != [(0, size - 1)] {
        return Err(format!(
            "FTP segmented transfer incomplete: {} of {size} bytes recorded",
            done.iter().map(|(start, end)| end - start + 1).sum::<u64>()
        ));
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(output)
        .map_err(|error| error.to_string())?;
    let actual = file.metadata().map_err(|error| error.to_string())?.len();
    if actual != size {
        return Err(format!(
            "FTP transfer size mismatch: expected {size}, received {actual}"
        ));
    }
    file.sync_all().map_err(|error| error.to_string())?;
    drop(file);
    crate::http_engine::write_progress(&shared.progress, size, size, 0.0, "downloading");
    let _ = std::fs::remove_file(&state_path);
    let _ = std::fs::remove_file(&single_state);
    Ok(size)
}

fn wrap_tls<'a>(stream: FtpSocket<'a>, host: &str) -> Result<Conn<'a>, String> {
    #[cfg(windows)]
    {
        let control = stream.control;
        control.poll()?;
        let cred = schannel::schannel_cred::SchannelCred::builder()
            // FTPS 数据通道需要恢复控制会话；本机 Schannel 的 TLS 1.3 重连被真实服务器拒绝。
            .enabled_protocols(&[schannel::schannel_cred::Protocol::Tls12])
            .acquire(schannel::schannel_cred::Direction::Outbound)
            .map_err(|error| error.to_string())?;
        let tls = schannel::tls_stream::Builder::new()
            .domain(host)
            .connect(cred.clone(), stream)
            .map_err(|error| {
                if let Err(stopped) = control.poll() {
                    return stopped;
                }
                format!("FTPS control TLS handshake failed: {error:?}")
            })?;
        control.poll()?;
        Ok(Conn::Tls(Box::new(tls), cred))
    }
    #[cfg(not(windows))]
    {
        let _ = (stream, host);
        Err("FTPS uses Windows Schannel in v6".into())
    }
}

fn take_plain<'a>(conn: Conn<'a>) -> Result<FtpSocket<'a>, String> {
    match conn {
        Conn::Plain(stream) => Ok(stream),
        #[cfg(windows)]
        Conn::Tls(_, _) => Err("control socket already TLS".into()),
    }
}

fn command(stream: &mut Conn<'_>, line: &str) -> Result<String, String> {
    stream
        .write_all(format!("{line}\r\n").as_bytes())
        .map_err(|error| error.to_string())?;
    read_reply(stream)
}

fn reply_code(reply: &str) -> Option<u16> {
    let bytes = reply.as_bytes().get(..3)?;
    if !bytes.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn require_reply_code(reply: &str, allowed: &[u16], action: &str) -> Result<(), String> {
    if reply_code(reply).is_some_and(|code| allowed.contains(&code)) {
        return Ok(());
    }
    let summary = reply.trim().chars().take(200).collect::<String>();
    let summary = if summary.is_empty() {
        "empty reply".to_string()
    } else {
        summary
    };
    Err(format!("FTP {action} rejected: {summary}"))
}

fn reply_is_complete(reply: &[u8]) -> Result<bool, String> {
    if !reply.ends_with(b"\r\n") {
        return Ok(false);
    }
    let first_end = reply
        .windows(2)
        .position(|pair| pair == b"\r\n")
        .ok_or_else(|| "FTP reply is missing a complete first line".to_string())?;
    let first = &reply[..first_end];
    if first.len() < 3 || !first[..3].iter().all(|byte| byte.is_ascii_digit()) {
        return Err("FTP reply is missing a valid status code".into());
    }
    if first.len() == 3 {
        return Ok(true);
    }
    match first[3] {
        b' ' => Ok(true),
        b'-' => {
            let code = &first[..3];
            let body = &reply[..reply.len() - 2];
            let last_start = body
                .windows(2)
                .rposition(|pair| pair == b"\r\n")
                .map(|index| index + 2)
                .unwrap_or(0);
            let last = &body[last_start..];
            Ok(last.len() >= 3
                && &last[..3] == code
                && (last.len() == 3 || last.get(3) == Some(&b' ')))
        }
        _ => Err("FTP reply status separator is invalid".into()),
    }
}

fn read_reply(stream: &mut Conn<'_>) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        if stream.read(&mut byte).map_err(|error| error.to_string())? == 0 {
            return Err("FTP control connection closed before a complete reply".into());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n") && reply_is_complete(&buf)? {
            return String::from_utf8(buf).map_err(|error| error.to_string());
        }
    }
    Err("FTP reply exceeds the 8192-byte safety limit".into())
}

fn parse_pasv_port(reply: &str) -> Result<u16, String> {
    let (_, address) = reply.split_once('(').ok_or("PASV missing host")?;
    let (address, _) = address.split_once(')').ok_or("PASV missing host")?;
    let nums: Vec<u8> = address
        .split(',')
        .map(|item| item.trim().parse::<u8>())
        .collect::<Result<_, _>>()
        .map_err(|_| "PASV address invalid".to_string())?;
    if nums.len() != 6 {
        return Err("PASV address invalid".into());
    }
    let port = u16::from_be_bytes([nums[4], nums[5]]);
    if port == 0 {
        return Err("PASV port invalid".into());
    }
    Ok(port)
}

fn parse_epsv_port(reply: &str) -> Result<u16, String> {
    let (_, address) = reply.split_once('(').ok_or("EPSV missing port")?;
    let (address, _) = address.rsplit_once(')').ok_or("EPSV missing port")?;
    let bytes = address.as_bytes();
    let delimiter = *bytes.first().ok_or("EPSV address invalid")?;
    if !(33..=126).contains(&delimiter)
        || bytes.len() < 5
        || bytes[1] != delimiter
        || bytes[2] != delimiter
        || bytes.last() != Some(&delimiter)
    {
        return Err("EPSV address invalid".into());
    }
    let port_text = &address[3..address.len() - 1];
    if !port_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("EPSV port invalid".into());
    }
    let port = port_text
        .parse::<u16>()
        .map_err(|_| "EPSV port invalid".to_string())?;
    if port == 0 {
        return Err("EPSV port invalid".into());
    }
    Ok(port)
}

#[cfg(test)]
mod tests;
