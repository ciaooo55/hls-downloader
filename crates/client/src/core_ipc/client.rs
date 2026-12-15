//! 客户端：命名管道连接、服务端身份校验和 `CoreIpcClient` 请求封装。

use super::*;
use crate::{CoreCommand, EventEnvelope};
use serde_json::Value;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Instant;

pub(super) const V7_HELLO_MIN_TIMEOUT: Duration = Duration::from_millis(1_500);
pub(super) const V7_HELLO_MAX_TIMEOUT: Duration = Duration::from_millis(5_000);

pub(super) fn hello_handshake_timeout(open_timeout: Duration) -> Duration {
    open_timeout.clamp(V7_HELLO_MIN_TIMEOUT, V7_HELLO_MAX_TIMEOUT)
}

#[cfg(windows)]
pub(super) fn token_user_sid(token: windows_sys::Win32::Foundation::HANDLE) -> Option<Vec<u8>> {
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, IsValidSid, TokenUser, TOKEN_USER,
    };
    let mut size = 0u32;
    // SAFETY: Null output buffer with length `0` queries the required byte size in `size` for the
    // open `TOKEN_QUERY` handle `token`.
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size);
    }
    if size < std::mem::size_of::<TOKEN_USER>() as u32 {
        return None;
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    let capacity_bytes = buffer.len() * std::mem::size_of::<usize>();
    // SAFETY: `buffer` is pointer-aligned (`usize`) and holds at least `size` writable bytes.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: `GetTokenInformation` populated `buffer` with a valid, pointer-aligned `TOKEN_USER`.
    let user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    if user.User.Sid.is_null() {
        return None;
    }
    // SAFETY: `user.User.Sid` points into `buffer`; `IsValidSid` verifies SID header/revision
    // validity as required before calling `GetLengthSid`.
    let valid_sid = unsafe { IsValidSid(user.User.Sid) } != 0;
    if !valid_sid {
        return None;
    }
    // SAFETY: `IsValidSid` succeeded for `user.User.Sid`.
    let sid_len = unsafe { GetLengthSid(user.User.Sid) } as usize;
    let buf_start = buffer.as_ptr() as usize;
    let sid_start = user.User.Sid as usize;
    if sid_len == 0
        || sid_start < buf_start
        || sid_start.saturating_add(sid_len) > buf_start.saturating_add(capacity_bytes)
    {
        return None;
    }
    // SAFETY: `user.User.Sid` is non-null, validated by `IsValidSid`, and its `sid_len` bytes lie
    // wholly within the initialized `buffer` allocation.
    let sid = unsafe { std::slice::from_raw_parts(user.User.Sid.cast::<u8>(), sid_len) };
    Some(sid.to_vec())
}

/// PID of the last Core pipe server that passed the same-user owner check; 0 when none.
pub(super) static VERIFIED_CORE_SERVER_PID: AtomicU32 = AtomicU32::new(0);

/// The Core process this client last connected to over the named pipe, after verifying it
/// runs as the current user. `None` before a pipe connection or over TCP loopback.
pub fn verified_core_server_pid() -> Option<u32> {
    match VERIFIED_CORE_SERVER_PID.load(Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

#[cfg(windows)]
pub(super) fn verify_pipe_server_owner(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut server_pid = 0u32;
    // SAFETY: `handle` is an open client named-pipe handle and `&mut server_pid` is writable.
    let got_pid = unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) };
    if got_pid == 0 || server_pid == 0 {
        return Err(format!(
            "GetNamedPipeServerProcessId failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if server_pid == std::process::id() {
        return Ok(());
    }
    let mut current_token = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle, and `&mut current_token`
    // receives an owned `TOKEN_QUERY` handle closed immediately after reading its user SID.
    let opened_current =
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut current_token) };
    if opened_current == 0 {
        return Err("Unable to inspect current process token".into());
    }
    let current_sid = token_user_sid(current_token);
    // SAFETY: `current_token` was opened by `OpenProcessToken` above and is closed once here.
    unsafe { CloseHandle(current_token) };
    let current_sid = current_sid.ok_or_else(|| "Unable to read current user SID".to_string())?;

    // SAFETY: Opens a non-inheritable query handle to `server_pid`, or returns null on failure.
    let server_process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
    if server_process.is_null() {
        return Err(format!(
            "Core pipe server PID {server_pid} owner verification failed"
        ));
    }
    let mut server_token = std::ptr::null_mut();
    // SAFETY: `server_process` is non-null and closed immediately after `OpenProcessToken`.
    let opened = unsafe { OpenProcessToken(server_process, TOKEN_QUERY, &mut server_token) } != 0;
    // SAFETY: `server_process` is uniquely owned here and closed once.
    unsafe { CloseHandle(server_process) };
    if !opened {
        return Err(format!(
            "Core pipe server PID {server_pid} token unavailable"
        ));
    }
    let server_sid = token_user_sid(server_token);
    // SAFETY: `server_token` was opened by a succeeded `OpenProcessToken` call and closed once here.
    unsafe { CloseHandle(server_token) };
    if server_sid.as_deref() != Some(current_sid.as_slice()) {
        return Err("Core pipe server belongs to a different user".into());
    }
    VERIFIED_CORE_SERVER_PID.store(server_pid, Ordering::Relaxed);
    Ok(())
}

pub(super) fn validate_client_response(
    prefix: &str,
    request: &CorePipeRequest,
    response: &CorePipeResponse,
) -> Result<(), String> {
    if let CorePipeResponse::Error { code, message, .. } = response {
        if code == "protocol_violation" {
            return Err(format!("{prefix} protocol_violation: {message}"));
        }
    }
    if !matches!(request, CorePipeRequest::Hello { .. })
        && matches!(response, CorePipeResponse::Hello { .. })
    {
        return Err(format!("{prefix} unexpected Hello response"));
    }
    if let (Some(req_id), Some(resp_id)) = (request.request_id(), response.request_id()) {
        if req_id != resp_id {
            return Err(format!(
                "{prefix} response request_id mismatch: expected {req_id}, got {resp_id}"
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
pub struct NamedPipeClient {
    stream: Option<OverlappedPipe>,
}

#[cfg(windows)]
impl NamedPipeClient {
    pub fn connect(name: &str, timeout_ms: u32) -> Result<Self, String> {
        Self::connect_inner(
            name,
            Instant::now() + Duration::from_millis(u64::from(timeout_ms)),
            true,
        )
    }

    pub fn connect_with_deadline(name: &str, deadline: Instant) -> Result<Self, String> {
        Self::connect_inner(name, deadline, false)
    }

    fn connect_inner(
        name: &str,
        deadline: Instant,
        allow_initial_attempt_if_expired: bool,
    ) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        };
        use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
        let wide_name =
            checked_wide(name).map_err(|reason| format!("CreateFileW pipe failed: {reason}"))?;
        let mut first_attempt = true;
        loop {
            if (!first_attempt || !allow_initial_attempt_if_expired)
                && deadline.saturating_duration_since(Instant::now()).is_zero()
            {
                return Err("CreateFileW pipe failed: timed out (deadline exceeded)".into());
            }
            first_attempt = false;
            // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 pipe path without interior NULs;
            // `CreateFileW` returns `INVALID_HANDLE_VALUE` on failure or a fresh overlapped handle.
            let raw_handle = unsafe {
                CreateFileW(
                    wide_name.as_ptr(),
                    FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | FILE_FLAG_OVERLAPPED
                        | SECURITY_SQOS_PRESENT
                        | SECURITY_IDENTIFICATION,
                    std::ptr::null_mut(),
                )
            };
            if raw_handle != INVALID_HANDLE_VALUE {
                let handle = OwnedWinHandle::from_raw(raw_handle)?;
                verify_pipe_server_owner(handle.raw())?;
                return Ok(Self {
                    stream: Some(OverlappedPipe::new(handle)?),
                });
            }
            let mut error = std::io::Error::last_os_error();
            let mut operation = "CreateFileW pipe";
            let remaining = deadline.saturating_duration_since(Instant::now());
            // WaitNamedPipe 不预留实例；其他客户端可能抢先打开，必须在同一总时限内重试。
            if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && !remaining.is_zero() {
                // Avoid passing 0 (`NMPWAIT_USE_DEFAULT_WAIT`) or `u32::MAX` (`NMPWAIT_WAIT_FOREVER`).
                let wait_ms = remaining.as_millis().clamp(1, (u32::MAX - 1) as u128) as u32;
                // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 pipe path live across the call.
                if unsafe { WaitNamedPipeW(wide_name.as_ptr(), wait_ms) } != 0 {
                    continue;
                }
                error = std::io::Error::last_os_error();
                operation = "WaitNamedPipeW";
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if error.raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) || remaining.is_zero() {
                return Err(format!("{operation} failed: {error}"));
            }
            // 最后一个旧实例关闭到服务端创建下一实例之间，WaitNamedPipe 会立即返回找不到文件。
            // 等待原期限内的新实例，不能在这个窗口提前报错，也不能空转占满 CPU。
            thread::sleep(Duration::from_millis(5).min(remaining));
        }
    }

    fn into_stream(self) -> Result<OverlappedPipe, String> {
        self.stream.ok_or_else(|| "Core pipe closed".into())
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        if let Some(stream) = &mut self.stream {
            stream.set_read_timeout(timeout);
        }
    }

    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        if let Some(stream) = &mut self.stream {
            stream.set_write_timeout(timeout);
        }
    }

    pub fn read_message_deadline<T: for<'de> serde::Deserialize<'de>>(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<T>, String> {
        self.stream
            .as_mut()
            .ok_or_else(|| "Core pipe closed".to_string())?
            .read_message_deadline(deadline, None)
    }

    fn request_inner(
        &mut self,
        request: &CorePipeRequest,
        write_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<CorePipeResponse, String> {
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| "Core pipe closed".to_string())?;
        stream.write_message_timeout(request, write_timeout)?;
        let response = stream
            .read_message_timeout(read_timeout)?
            .ok_or_else(|| "Core pipe closed".to_string())?;
        validate_client_response("Core pipe", request, &response)?;
        self.stream = Some(stream);
        Ok(response)
    }

    pub fn request(&mut self, request: &CorePipeRequest) -> Result<CorePipeResponse, String> {
        self.request_inner(
            request,
            V7_FRAME_READ_TIMEOUT,
            client_request_read_timeout(request),
        )
    }

    pub fn request_with_timeout(
        &mut self,
        request: &CorePipeRequest,
        timeout: Duration,
    ) -> Result<CorePipeResponse, String> {
        self.request_with_deadline_inner(request, Instant::now() + timeout, Some(timeout))
    }

    pub fn request_with_deadline(
        &mut self,
        request: &CorePipeRequest,
        deadline: Instant,
    ) -> Result<CorePipeResponse, String> {
        self.request_with_deadline_inner(request, deadline, None)
    }

    fn request_with_deadline_inner(
        &mut self,
        request: &CorePipeRequest,
        deadline: Instant,
        timeout_budget: Option<Duration>,
    ) -> Result<CorePipeResponse, String> {
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| "Core pipe closed".to_string())?;
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(match timeout_budget {
                Some(timeout) => format!(
                    "Core pipe request timed out after {} ms",
                    timeout.as_millis()
                ),
                None => "Core pipe request timed out (deadline exceeded)".into(),
            });
        }
        stream.write_message_deadline(request, deadline)?;
        let response = stream
            .read_message_deadline(deadline, timeout_budget)?
            .ok_or_else(|| "Core pipe closed".to_string())?;
        validate_client_response("Core pipe", request, &response)?;
        self.stream = Some(stream);
        Ok(response)
    }
}

#[cfg(windows)]
impl Read for NamedPipeClient {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(stream) = &mut self.stream else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Core pipe closed",
            ));
        };
        stream.read(buf)
    }
}

#[cfg(windows)]
impl Write for NamedPipeClient {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(stream) = &mut self.stream else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Core pipe closed",
            ));
        };
        stream.write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Core pipe closed",
            ));
        };
        stream.write_all(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Core pipe closed",
            ));
        };
        stream.flush()
    }
}

pub struct CoreIpcClient {
    transport: IpcTransport,
}

pub(super) enum IpcTransport {
    Tcp(TcpStream),
    #[cfg(windows)]
    Pipe(OverlappedPipe),
    Closed,
}

pub(super) fn client_request_read_timeout(request: &CorePipeRequest) -> Duration {
    match request {
        CorePipeRequest::WaitEvents { timeout_ms, .. }
        | CorePipeRequest::WaitEventBatch { timeout_ms, .. } => {
            Duration::from_millis(timeout_ms.clamp(&1, &60_000) + 30_000)
        }
        _ => Duration::from_secs(180),
    }
}

impl IpcTransport {
    fn request_with_timeout(
        &mut self,
        request: &CorePipeRequest,
        timeout: Option<Duration>,
    ) -> Result<CorePipeResponse, String> {
        let mut active = std::mem::replace(self, Self::Closed);
        let (prefix, response) = match &mut active {
            Self::Tcp(stream) => {
                let write_timeout = timeout.unwrap_or(V7_FRAME_READ_TIMEOUT);
                let read_timeout = timeout.unwrap_or_else(|| client_request_read_timeout(request));
                stream
                    .set_write_timeout(Some(write_timeout))
                    .map_err(|e| format!("Core stream write timeout: {e}"))?;
                stream
                    .set_read_timeout(Some(read_timeout))
                    .map_err(|e| format!("Core stream read timeout: {e}"))?;
                write_message(stream, request)?;
                let response =
                    read_message(stream)?.ok_or_else(|| "Core IPC closed".to_string())?;
                ("Core IPC", response)
            }
            #[cfg(windows)]
            Self::Pipe(stream) => {
                let write_timeout = timeout.unwrap_or(V7_FRAME_READ_TIMEOUT);
                let read_timeout = timeout.unwrap_or_else(|| client_request_read_timeout(request));
                stream.write_message_timeout(request, write_timeout)?;
                let response = stream
                    .read_message_timeout(read_timeout)?
                    .ok_or_else(|| "Core pipe closed".to_string())?;
                ("Core pipe", response)
            }
            Self::Closed => return Err("Core IPC closed".into()),
        };
        validate_client_response(prefix, request, &response)?;
        *self = active;
        Ok(response)
    }

    fn request(&mut self, request: &CorePipeRequest) -> Result<CorePipeResponse, String> {
        self.request_with_timeout(request, None)
    }
}

/// 三个"写入类"客户端方法的应答分类。单独抽成纯函数是为了可测：transport
/// 要在管道/套接字上才能构造，而这些分类规则正是版本偏差会栽倒的地方。
///
/// 以前这三个方法的兜底分支是 `_ => Ok(())`：对端换了构建、回了别的形状
/// （Hello、Snapshot、残缺的 Credential，或者干脆是另一类请求的应答），上层只看到
/// "设置保存成功"。往库里写设置失败而 UI 不报错，用户以为偏好已经生效。
pub(super) fn store_setting_response(response: CorePipeResponse) -> Result<(), String> {
    match response {
        CorePipeResponse::Settings { .. } | CorePipeResponse::Events { .. } => Ok(()),
        CorePipeResponse::Error { message, .. } => Err(message),
        other => Err(format!("unexpected store-setting response: {other:?}")),
    }
}

pub(super) fn store_credential_response(response: CorePipeResponse) -> Result<(), String> {
    match response {
        CorePipeResponse::Credential {
            protected_blob: Some(_),
            ..
        } => Ok(()),
        CorePipeResponse::Error { message, .. } => Err(message),
        other => Err(format!("unexpected store-credential response: {other:?}")),
    }
}

pub(super) fn save_handoff_response(response: CorePipeResponse) -> Result<(), String> {
    match response {
        CorePipeResponse::Handoffs { .. } => Ok(()),
        CorePipeResponse::Error { message, .. } => Err(message),
        other => Err(format!("unexpected save-handoff response: {other:?}")),
    }
}

impl CoreIpcClient {
    pub fn connect_addr(addr: std::net::SocketAddr) -> Result<Self, String> {
        Self::connect_addr_timeout(addr, Duration::from_secs(5))
    }

    /// TCP 回环连接，总时限由调用方给出（包含所有重试）。
    pub fn connect_addr_timeout(
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> Result<Self, String> {
        if !addr.ip().is_loopback() {
            return Err(format!("Core TCP client requires loopback, got {addr}"));
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let attempt = remaining.clamp(Duration::from_millis(1), Duration::from_millis(200));
            match TcpStream::connect_timeout(&addr, attempt) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    let hello_timeout = hello_handshake_timeout(timeout);
                    let mut client = Self {
                        transport: IpcTransport::Tcp(stream),
                    };
                    match client
                        .transport
                        .request_with_timeout(&hello_request(), Some(hello_timeout))?
                    {
                        CorePipeResponse::Hello {
                            protocol, version, ..
                        } if protocol == V7_PROTOCOL_NAME && version == V7_PROTOCOL_VERSION => {
                            return Ok(client);
                        }
                        other => {
                            return Err(format!("Core hello rejected: {other:?}"));
                        }
                    }
                }
                Err(error) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(format!("Core connect {addr}: {error}"));
                    }
                    thread::sleep(Duration::from_millis(40));
                }
            }
        }
    }

    pub fn connect() -> Result<Self, String> {
        Self::connect_existing(Duration::from_secs(2))
    }

    /// Connect to an already-running Core without imposing the full product
    /// startup wait. Native Messaging uses this short probe before it decides
    /// whether it needs to launch the single-instance engine.
    pub fn connect_existing(timeout: Duration) -> Result<Self, String> {
        let deadline = std::time::Instant::now() + timeout;
        #[cfg(windows)]
        {
            let last_error = loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                let pipe_timeout = remaining.as_millis().clamp(1, 40) as u32;
                match Self::connect_pipe_timeout(&v7_pipe_name(), pipe_timeout) {
                    Ok(client) => return Ok(client),
                    Err(error) => {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            break error;
                        }
                        thread::sleep(Duration::from_millis(10).min(remaining));
                    }
                }
            };
            // 所有管道超时出口都必须执行策略检查，不能在时限边界意外进入 TCP 的五秒重试。
            if !tcp_loopback_enabled() {
                return Err(last_error);
            }
        }
        // 调用方给的时限覆盖整个探测：管道用剩的时间才留给 TCP，不再固定等 5 秒。
        // 至少留 200ms，保证回环端口有一次完整的连接尝试。
        let remaining = deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(Duration::from_millis(200));
        Self::connect_addr_timeout(default_core_bind()?, remaining)
    }

    #[cfg(windows)]
    pub fn connect_pipe(name: &str) -> Result<Self, String> {
        Self::connect_pipe_timeout(name, 2_000)
    }

    #[cfg(windows)]
    pub(super) fn connect_pipe_timeout(name: &str, timeout_ms: u32) -> Result<Self, String> {
        let pipe = NamedPipeClient::connect(name, timeout_ms)?;
        // `timeout_ms` bounds waiting for the pipe instance to open; once opened,
        // give the `Hello` RPC its own bounded handshake deadline so a Core under
        // CPU/I/O load never fails `Hello` due to only ~50ms remaining.
        let hello_timeout = hello_handshake_timeout(Duration::from_millis(u64::from(timeout_ms)));
        let mut client = Self {
            transport: IpcTransport::Pipe(pipe.into_stream()?),
        };
        match client
            .transport
            .request_with_timeout(&hello_request(), Some(hello_timeout))?
        {
            CorePipeResponse::Hello {
                protocol, version, ..
            } if protocol == V7_PROTOCOL_NAME && version == V7_PROTOCOL_VERSION => Ok(client),
            other => Err(format!("Core pipe hello rejected: {other:?}")),
        }
    }

    pub fn request(&mut self, request: &CorePipeRequest) -> Result<CorePipeResponse, String> {
        self.transport.request(request)
    }

    pub fn command(&mut self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String> {
        match self.request(&CorePipeRequest::Command {
            request_id: 1,
            command,
        })? {
            CorePipeResponse::Events { events, .. } => Ok(events),
            CorePipeResponse::Error { message, .. } => Err(message),
            other => Err(format!("unexpected Core command response: {other:?}")),
        }
    }

    pub fn snapshot(&mut self) -> Result<Vec<crate::TaskSnapshot>, String> {
        self.snapshot_state().map(|(tasks, _)| tasks)
    }

    pub fn snapshot_state(&mut self) -> Result<(Vec<crate::TaskSnapshot>, u64), String> {
        self.snapshot_state_with_browser()
            .map(|(tasks, latest_sequence, _)| (tasks, latest_sequence))
    }

    /// Read bounded pages and reconcile changes made while the pages were read.
    /// A row's page sequence prevents older replay events from overwriting it.
    #[cfg(test)]
    pub(super) fn paged_snapshot_state(
        &mut self,
    ) -> Result<(Vec<crate::TaskSnapshot>, u64), String> {
        self.snapshot_state_with_browser()
            .map(|(tasks, sequence, _)| (tasks, sequence))
    }

    pub fn snapshot_state_with_browser(
        &mut self,
    ) -> Result<(Vec<crate::TaskSnapshot>, u64, bool), String> {
        use std::collections::BTreeMap;
        'retry: for _ in 0..3 {
            let mut tasks = BTreeMap::<String, (crate::TaskSnapshot, u64)>::new();
            let mut cursor: Option<String> = None;
            let mut baseline = None;
            let (target, mut browser_connected) = loop {
                let page = self.task_page(cursor.as_deref(), 128)?;
                baseline.get_or_insert(page.sequence);
                let page_browser_connected = page.browser_connected;
                for task in page.tasks {
                    tasks.insert(task.task_id.clone(), (task, page.sequence));
                }
                match page.next {
                    Some(next) if cursor.as_ref().is_none_or(|current| next > *current) => {
                        cursor = Some(next)
                    }
                    Some(_) => return Err("Core task cursor did not advance".into()),
                    None => break (page.sequence, page_browser_connected),
                }
            };
            let mut after = baseline.unwrap_or(target);
            while after < target {
                let batch = self.wait_event_batch(after, 1)?;
                if batch.resync_required {
                    continue 'retry;
                }
                if batch.events.is_empty() {
                    return Err("Core event history ended before task pages".into());
                }
                for envelope in batch.events {
                    if envelope.sequence <= after {
                        return Err("Core event sequence did not advance".into());
                    }
                    after = envelope.sequence;
                    match envelope.event {
                        crate::CoreEvent::TaskCreated { snapshot }
                        | crate::CoreEvent::TaskUpdated { snapshot }
                        | crate::CoreEvent::TaskProgress { snapshot } => {
                            if tasks
                                .get(&snapshot.task_id)
                                .is_none_or(|(_, version)| after > *version)
                            {
                                tasks.insert(snapshot.task_id.clone(), (snapshot, after));
                            }
                        }
                        crate::CoreEvent::TaskDeleted { task_id }
                            if tasks
                                .get(&task_id)
                                .is_some_and(|(_, version)| after > *version) =>
                        {
                            tasks.remove(&task_id);
                        }
                        crate::CoreEvent::BrowserStatus { connected, .. } => {
                            browser_connected = connected;
                        }
                        _ => {}
                    }
                }
            }
            let mut tasks: Vec<_> = tasks.into_values().map(|(snapshot, _)| snapshot).collect();
            tasks.sort_by(|a, b| (a.queue_index, &a.task_id).cmp(&(b.queue_index, &b.task_id)));
            return Ok((tasks, after, browser_connected));
        }
        Err("任务变化过快，需重新同步".into())
    }

    pub fn task_page(
        &mut self,
        after_task_id: Option<&str>,
        limit: usize,
    ) -> Result<hls_protocol::TaskPage, String> {
        match self.request(&CorePipeRequest::ListTasks {
            request_id: 1,
            after_task_id: after_task_id.map(str::to_owned),
            limit,
        })? {
            CorePipeResponse::TaskPage { page, .. } => Ok(page),
            CorePipeResponse::Error { message, .. } => Err(message),
            other => Err(format!("unexpected Core task page: {other:?}")),
        }
    }

    pub fn wait_event_batch(
        &mut self,
        after_sequence: u64,
        timeout_ms: u64,
    ) -> Result<hls_protocol::EventBatch, String> {
        match self.request(&CorePipeRequest::WaitEventBatch {
            request_id: 1,
            after_sequence,
            timeout_ms,
        })? {
            CorePipeResponse::EventBatch { batch, .. } => Ok(batch),
            CorePipeResponse::Error { message, .. } => Err(message),
            other => Err(format!("unexpected Core event batch: {other:?}")),
        }
    }

    pub fn wait_events(
        &mut self,
        after_sequence: u64,
        timeout_ms: u64,
    ) -> Result<Vec<EventEnvelope>, String> {
        match self.request(&CorePipeRequest::WaitEvents {
            request_id: 1,
            after_sequence,
            timeout_ms,
        })? {
            CorePipeResponse::Events { events, .. } => Ok(events),
            CorePipeResponse::Error { message, .. } => Err(message),
            other => Err(format!("unexpected Core wait: {other:?}")),
        }
    }

    pub fn load_settings(&mut self) -> Result<CorePipeResponse, String> {
        self.request(&CorePipeRequest::LoadSettings { request_id: 1 })
    }

    pub fn store_setting(&mut self, key: &str, value: Value) -> Result<(), String> {
        let response = self.request(&CorePipeRequest::StoreSetting {
            request_id: 1,
            key: key.into(),
            value,
        })?;
        store_setting_response(response)
    }

    pub fn store_settings(
        &mut self,
        values: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), String> {
        let response = self.request(&CorePipeRequest::StoreSettings {
            request_id: 1,
            values,
        })?;
        store_setting_response(response)
    }

    pub fn store_credential(
        &mut self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String> {
        let response = self.request(&CorePipeRequest::StoreCredential {
            request_id: 1,
            credential_ref: credential_ref.into(),
            protected_blob: protected_blob.into(),
            kind: kind.into(),
        })?;
        store_credential_response(response)
    }

    pub fn load_credential(&mut self, credential_ref: &str) -> Result<Option<String>, String> {
        match self.request(&CorePipeRequest::LoadCredential {
            request_id: 1,
            credential_ref: credential_ref.into(),
        })? {
            CorePipeResponse::Credential { protected_blob, .. } => Ok(protected_blob),
            CorePipeResponse::Error { message, .. } => Err(message),
            other => Err(format!("unexpected credential response: {other:?}")),
        }
    }

    pub fn delete_credential(&mut self, credential_ref: &str) -> Result<(), String> {
        match self.request(&CorePipeRequest::DeleteCredential {
            request_id: 1,
            credential_ref: credential_ref.into(),
        })? {
            CorePipeResponse::Credential {
                protected_blob: None,
                ..
            } => Ok(()),
            CorePipeResponse::Error { message, .. } => Err(message),
            other => Err(format!("unexpected credential delete response: {other:?}")),
        }
    }

    pub fn save_handoff(
        &mut self,
        handoff_id: &str,
        handoff_json: &str,
        status: &str,
        task_id: Option<&str>,
        created_at_ms: u64,
    ) -> Result<(), String> {
        let response = self.request(&CorePipeRequest::SaveHandoff {
            request_id: 1,
            handoff_id: handoff_id.into(),
            handoff_json: handoff_json.into(),
            status: status.into(),
            task_id: task_id.map(str::to_string),
            created_at_ms,
        })?;
        save_handoff_response(response)
    }

    pub fn load_handoffs(&mut self) -> Result<Vec<String>, String> {
        self.query_handoffs(None, None, false)
    }

    pub fn query_handoffs(
        &mut self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String> {
        let mut result = Vec::new();
        let mut after = None;
        loop {
            match self.request(&CorePipeRequest::LoadHandoffs {
                request_id: 1,
                handoff_id: handoff_id.map(str::to_owned),
                client_request_id: client_request_id.map(str::to_owned),
                pending_only,
                paged: true,
                after,
            })? {
                CorePipeResponse::Handoffs { items, next, .. } => {
                    result.extend(items);
                    match next {
                        Some(key) if after.is_none_or(|previous| key > previous) => {
                            after = Some(key)
                        }
                        Some(_) => return Err("接管分页游标未前进".into()),
                        None => return Ok(result),
                    }
                }
                CorePipeResponse::Error { message, .. } => return Err(message),
                other => return Err(format!("unexpected handoff response: {other:?}")),
            }
        }
    }
}
