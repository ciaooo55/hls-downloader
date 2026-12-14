//! 服务端：连接槽位、命名管道监听和测试/Linux 用的回环 TCP 监听。

use super::*;
use crate::CoreCommand;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

// Clients keep pooled connections idle for at most 60 seconds. Keep the server
// bound finite without invalidating a connection that the client may still reuse.
pub(super) const V7_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(120);

// 报完协议违规后收连接前，等对端把残留输入收尾的最长时间。见 linger_close。
pub(super) const V7_LINGER_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

// The UI activation listener stops through AtomicBool; Core also signals the
// manual-reset stop event to wake its accept loop immediately.
#[cfg(windows)]
pub(super) const V7_ACCEPT_STOP_CHECK_MS: u32 = 50;

// 每连接一线程模型下的并发连接上限。命名管道在接收前等待槽位，
// TCP 对超限连接立即关闭；客户端连接过程受自身超时约束。
pub const MAX_IPC_CONNECTIONS: usize = 64;

pub(super) struct ConnectionSlots {
    active: Mutex<usize>,
    freed: Condvar,
}

impl ConnectionSlots {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(0),
            freed: Condvar::new(),
        })
    }

    fn try_claim(self: &Arc<Self>) -> Option<ConnectionSlot> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active < MAX_IPC_CONNECTIONS {
            *active += 1;
            Some(ConnectionSlot(Arc::clone(self)))
        } else {
            None
        }
    }

    #[cfg(windows)]
    fn claim_or_stop(self: &Arc<Self>, is_stopped: impl Fn() -> bool) -> Option<ConnectionSlot> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_stopped() {
                return None;
            }
            if *active < MAX_IPC_CONNECTIONS {
                *active += 1;
                return Some(ConnectionSlot(Arc::clone(self)));
            }
            let (guard, _) = self
                .freed
                .wait_timeout(
                    active,
                    Duration::from_millis(u64::from(V7_ACCEPT_STOP_CHECK_MS)),
                )
                .unwrap_or_else(|e| e.into_inner());
            active = guard;
        }
    }

    #[cfg(windows)]
    fn notify_all(&self) {
        let _guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        self.freed.notify_all();
    }

    #[cfg(all(test, windows))]
    fn count(&self) -> usize {
        *self.active.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// 声明一个连接线程槽位；Drop 保证 panic 路径也不泄漏计数并立即唤醒等待者。
pub(super) struct ConnectionSlot(Arc<ConnectionSlots>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        self.0.freed.notify_one();
    }
}

/// Immediate shutdown signal for [`NamedPipeServer`], backed by a Windows
/// manual-reset event handle so idle overlapped `ConnectNamedPipe` and idle
/// connection reads wake without polling delays.
#[cfg(windows)]
#[derive(Clone)]
pub struct NamedPipeStopHandle {
    signaled: Arc<AtomicBool>,
    event: Option<Arc<OwnedWinHandle>>,
    slots: Arc<ConnectionSlots>,
}

#[cfg(windows)]
impl NamedPipeStopHandle {
    pub fn signal(&self) {
        self.signaled.store(true, Ordering::SeqCst);
        if let Some(event) = &self.event {
            event.set_event();
        }
        self.slots.notify_all();
    }

    pub(super) fn is_signaled(&self) -> bool {
        self.signaled.load(Ordering::SeqCst)
    }

    pub(super) fn event_raw(&self) -> Option<windows_sys::Win32::Foundation::HANDLE> {
        self.event.as_ref().map(|event| event.raw())
    }
}

#[cfg(windows)]
pub(super) fn read_server_pipe_message<T: for<'de> Deserialize<'de>>(
    pipe: &mut OverlappedPipe,
    stop_handle: &NamedPipeStopHandle,
    idle_timeout: Duration,
    frame_timeout: Duration,
) -> Result<Option<T>, String> {
    // True overlapped ReadFile wakes immediately when data arrives or stop fires,
    // without PeekNamedPipe polling sleeps.
    let mut header_deadline = Instant::now() + idle_timeout;
    let mut header_timeout_budget = idle_timeout;
    let mut header = [0u8; 4];
    let mut offset = 0;
    while offset < header.len() {
        match pipe.read_once(
            &mut header[offset..],
            Some(header_deadline),
            Some(stop_handle),
        ) {
            OverlappedOutcome::Completed(0) | OverlappedOutcome::Eof => {
                return if offset == 0 {
                    Ok(None)
                } else {
                    Err("Core pipe closed in frame header".into())
                };
            }
            OverlappedOutcome::Completed(count) => {
                if offset == 0 {
                    // Once the first header byte arrives, tighten the remaining header
                    // deadline to the frame budget so partial headers cannot pin a slot
                    // for the full idle timeout.
                    let tightened = Instant::now() + frame_timeout;
                    if tightened < header_deadline {
                        header_deadline = tightened;
                        header_timeout_budget = frame_timeout;
                    }
                }
                offset += count as usize;
            }
            OverlappedOutcome::Stopped => return Ok(None),
            OverlappedOutcome::TimedOut => {
                return if offset == 0 {
                    Ok(None)
                } else {
                    Err(format!(
                        "Core pipe frame read timed out after {} ms",
                        header_timeout_budget.as_millis()
                    ))
                };
            }
            OverlappedOutcome::OsError(code) => {
                let error = std::io::Error::from_raw_os_error(code as i32);
                return Err(format!("Core pipe read header: {error}"));
            }
        }
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > V7_PIPE_MAX_FRAME {
        return Err("Core pipe frame too large".into());
    }
    // A complete header starts one absolute body budget; progress cannot renew it.
    let body_deadline = Instant::now() + frame_timeout;
    let mut payload = vec![0u8; length];
    let mut offset = 0;
    while offset < length {
        match pipe.read_once(
            &mut payload[offset..],
            Some(body_deadline),
            Some(stop_handle),
        ) {
            OverlappedOutcome::Completed(0) | OverlappedOutcome::Eof => {
                return Err("Core pipe closed during frame payload".into());
            }
            OverlappedOutcome::Completed(count) => offset += count as usize,
            OverlappedOutcome::Stopped => return Ok(None),
            OverlappedOutcome::TimedOut => {
                return Err(format!(
                    "Core pipe frame read timed out after {} ms",
                    frame_timeout.as_millis()
                ));
            }
            OverlappedOutcome::OsError(code) => {
                let error = std::io::Error::from_raw_os_error(code as i32);
                return Err(format!("Core pipe read payload: {error}"));
            }
        }
    }
    let mut frame = header.to_vec();
    frame.extend_from_slice(&payload);
    decode_message(&frame).map(Some)
}

pub(super) fn read_server_tcp_message<T: for<'de> Deserialize<'de>>(
    stream: &mut TcpStream,
) -> Result<Option<T>, String> {
    read_server_tcp_message_with_timeouts(stream, V7_IDLE_READ_TIMEOUT, V7_FRAME_READ_TIMEOUT)
}

pub(super) fn read_server_tcp_message_with_timeouts<T: for<'de> Deserialize<'de>>(
    stream: &mut TcpStream,
    idle_timeout: Duration,
    frame_timeout: Duration,
) -> Result<Option<T>, String> {
    let mut header = [0u8; 4];
    let mut header_deadline = Instant::now() + idle_timeout;
    let mut header_timeout_budget = idle_timeout;
    let mut header_offset = 0;
    while header_offset < header.len() {
        let remaining = header_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return if header_offset == 0 {
                Ok(None)
            } else {
                Err(format!(
                    "Core stream header read timed out after {} ms",
                    header_timeout_budget.as_millis()
                ))
            };
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("Core stream idle timeout: {error}"))?;
        match stream.read(&mut header[header_offset..]) {
            Ok(0) if header_offset == 0 => return Ok(None),
            Ok(0) => return Err("Core stream closed during frame header".into()),
            Ok(read) => {
                if header_offset == 0 && read > 0 {
                    let tightened = Instant::now() + frame_timeout;
                    if tightened < header_deadline {
                        header_deadline = tightened;
                        header_timeout_budget = frame_timeout;
                    }
                }
                header_offset += read;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return if header_offset == 0 {
                    Ok(None)
                } else {
                    Err(format!(
                        "Core stream header read timed out after {} ms",
                        header_timeout_budget.as_millis()
                    ))
                };
            }
            Err(error) => return Err(format!("Core stream read header: {error}")),
        }
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > V7_PIPE_MAX_FRAME {
        return Err("Core pipe frame too large".into());
    }

    let deadline = Instant::now() + frame_timeout;
    let mut payload = vec![0u8; length];
    let mut offset = 0;
    while offset < length {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "Core stream frame read timed out after {} ms",
                frame_timeout.as_millis()
            ));
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("Core stream frame timeout: {error}"))?;
        match stream.read(&mut payload[offset..]) {
            Ok(0) => return Err("Core stream closed during frame payload".into()),
            Ok(read) => offset += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "Core stream frame read timed out after {} ms",
                    frame_timeout.as_millis()
                ));
            }
            Err(error) => return Err(format!("Core stream read payload: {error}")),
        }
    }
    let mut frame = header.to_vec();
    frame.extend_from_slice(&payload);
    decode_message(&frame).map(Some)
}

#[cfg(windows)]
pub(super) struct OwnerPipeSd(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for OwnerPipeSd {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`
            // via `LocalAlloc` and is freed once when `OwnerPipeSd` drops after `serve_loop_inner` exits.
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub(super) fn owner_pipe_sd() -> Option<OwnerPipeSd> {
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    let sddl: Vec<u16> = "D:P(A;;GA;;;OW)(A;;GA;;;SY)\0".encode_utf16().collect();
    let mut sd = std::ptr::null_mut();
    // SAFETY: `sddl` is a static NUL-terminated UTF-16 SDDL string, `1` is `SDDL_REVISION_1`, and
    // `&mut sd` receives a `LocalAlloc`-backed security descriptor freed by `OwnerPipeSd::drop`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        None
    } else {
        Some(OwnerPipeSd(sd))
    }
}

#[cfg(windows)]
pub(super) enum PipeAcceptOutcome {
    Connected(OverlappedPipe),
    ClientDisconnectedEarly,
    Stopped,
}

#[cfg(windows)]
pub(super) enum PipeAcceptError {
    StartupFailed(String),
    Transient(String),
}

#[cfg(windows)]
pub struct NamedPipeServer {
    name: String,
    idle_read_timeout: Duration,
    frame_read_timeout: Duration,
    stop_event: Option<Arc<OwnedWinHandle>>,
    stop_signaled: Arc<AtomicBool>,
    slots: Arc<ConnectionSlots>,
}

#[cfg(windows)]
impl NamedPipeServer {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            idle_read_timeout: V7_IDLE_READ_TIMEOUT,
            frame_read_timeout: V7_FRAME_READ_TIMEOUT,
            stop_event: OwnedWinHandle::new_manual_reset_event().ok().map(Arc::new),
            stop_signaled: Arc::new(AtomicBool::new(false)),
            slots: ConnectionSlots::new(),
        }
    }

    /// Returns a cloneable stop handle that sets this server's manual-reset
    /// Windows stop event so an idle `ConnectNamedPipe` wakes immediately.
    pub fn stop_handle(&self) -> NamedPipeStopHandle {
        NamedPipeStopHandle {
            signaled: Arc::clone(&self.stop_signaled),
            event: self.stop_event.as_ref().map(Arc::clone),
            slots: Arc::clone(&self.slots),
        }
    }

    /// Signals this server's manual-reset stop event immediately.
    pub fn signal_stop(&self) {
        self.stop_handle().signal();
    }

    #[cfg(test)]
    pub(super) fn with_timeouts(
        mut self,
        idle_read_timeout: Duration,
        frame_read_timeout: Duration,
    ) -> Self {
        self.idle_read_timeout = idle_read_timeout;
        self.frame_read_timeout = frame_read_timeout;
        self
    }

    #[cfg(test)]
    pub(super) fn claimed_slots(&self) -> usize {
        self.slots.count()
    }

    fn is_stopped(&self, stop: &AtomicBool) -> bool {
        stop.load(Ordering::SeqCst) || self.stop_signaled.load(Ordering::SeqCst)
    }

    fn wait_backoff_or_stop(&self, stop: &AtomicBool, millis: u32) {
        if self.is_stopped(stop) {
            return;
        }
        if let Some(event) = &self.stop_event {
            // SAFETY: `event.raw()` is a live manual-reset event handle owned by `self.stop_event`.
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(event.raw(), millis);
            }
        } else {
            thread::sleep(Duration::from_millis(u64::from(millis)));
        }
    }

    pub fn serve_loop(
        &self,
        stop: Arc<AtomicBool>,
        handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync>,
    ) -> Result<(), String> {
        self.serve_loop_inner(stop, handler, None)
    }

    pub fn serve_loop_with_ready(
        &self,
        stop: Arc<AtomicBool>,
        handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync>,
        ready: std::sync::mpsc::SyncSender<Result<(), String>>,
    ) -> Result<(), String> {
        self.serve_loop_inner(stop, handler, Some(ready))
    }

    fn serve_loop_inner(
        &self,
        stop: Arc<AtomicBool>,
        handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync>,
        mut ready: Option<std::sync::mpsc::SyncSender<Result<(), String>>>,
    ) -> Result<(), String> {
        struct ServerExitGuard(NamedPipeStopHandle);
        impl Drop for ServerExitGuard {
            fn drop(&mut self) {
                self.0.signal();
            }
        }

        if self.is_stopped(&stop) {
            let error = "named pipe startup canceled before ready".to_string();
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.clone()));
            }
            return Err(error);
        }

        let owner_sd = match owner_pipe_sd() {
            Some(value) => value,
            None => {
                let error = "named pipe owner DACL unavailable".to_string();
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error.clone()));
                }
                return Err(error);
            }
        };
        let connect_event = match OwnedWinHandle::new_manual_reset_event() {
            Ok(event) => event,
            Err(error) => {
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error.clone()));
                }
                return Err(error);
            }
        };
        let wide_name = match checked_wide(&self.name) {
            Ok(wide_name) => wide_name,
            Err(reason) => {
                let error = format!("CreateNamedPipeW failed: {reason}");
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error.clone()));
                }
                return Err(error);
            }
        };
        let _exit_guard = ServerExitGuard(self.stop_handle());
        let mut is_first_instance = true;

        while !self.is_stopped(&stop) {
            // Reserve capacity before accepting. Recently closed clients may still
            // occupy reader threads; accepting then dropping loses valid requests.
            let Some(slot) = self.slots.claim_or_stop(|| self.is_stopped(&stop)) else {
                return Ok(());
            };
            let first_ready = ready.take();
            let first_instance = is_first_instance;
            match self.serve_once_inner(
                &wide_name,
                &owner_sd,
                &connect_event,
                first_ready.as_ref(),
                first_instance,
                &stop,
            ) {
                Ok(PipeAcceptOutcome::Connected(stream)) => {
                    is_first_instance = false;
                    if self.is_stopped(&stop) {
                        break;
                    }
                    let handler = Arc::clone(&handler);
                    let stop = Arc::clone(&stop);
                    let stop_handle = self.stop_handle();
                    let idle_timeout = self.idle_read_timeout;
                    let frame_timeout = self.frame_read_timeout;
                    thread::spawn(move || {
                        let _slot = slot;
                        handle_pipe_stream(
                            stream,
                            handler.as_ref(),
                            &stop,
                            &stop_handle,
                            idle_timeout,
                            frame_timeout,
                        );
                    });
                }
                Ok(PipeAcceptOutcome::ClientDisconnectedEarly) => {
                    is_first_instance = false;
                }
                Ok(PipeAcceptOutcome::Stopped) => {
                    break;
                }
                Err(PipeAcceptError::StartupFailed(error)) => {
                    return Err(error);
                }
                Err(PipeAcceptError::Transient(error)) => {
                    if self.is_stopped(&stop) {
                        break;
                    }
                    eprintln!("Core named pipe accept: {error}");
                    self.wait_backoff_or_stop(&stop, 40);
                }
            }
        }
        Ok(())
    }

    fn serve_once_inner(
        &self,
        wide_name: &[u16],
        owner_sd: &OwnerPipeSd,
        connect_event: &OwnedWinHandle,
        ready: Option<&std::sync::mpsc::SyncSender<Result<(), String>>>,
        first_instance: bool,
        stop: &AtomicBool,
    ) -> Result<PipeAcceptOutcome, PipeAcceptError> {
        use windows_sys::Win32::Foundation::{
            GetLastError, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_CONNECTED,
            ERROR_PIPE_NOT_CONNECTED, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
        };
        use windows_sys::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let attrs = windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>()
                as u32,
            lpSecurityDescriptor: owner_sd.0,
            bInheritHandle: 0,
        };
        let open_mode = if first_instance {
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED
        };
        // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 pipe name without interior NULs, and
        // `attrs` references `owner_sd.0`, which remains alive across `CreateNamedPipeW`.
        let raw_handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                V7_PIPE_MAX_FRAME as u32,
                V7_PIPE_MAX_FRAME as u32,
                0,
                &attrs,
            )
        };
        if raw_handle == INVALID_HANDLE_VALUE {
            // SAFETY: `GetLastError` reads thread-local Win32 error state after `CreateNamedPipeW`.
            let last_error = unsafe { GetLastError() };
            let error = format!("CreateNamedPipeW failed: {last_error}");
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.clone()));
            }
            return Err(if first_instance {
                PipeAcceptError::StartupFailed(error)
            } else {
                PipeAcceptError::Transient(error)
            });
        }
        let handle = OwnedWinHandle::from_raw(raw_handle).map_err(|error| {
            let error = format!("CreateNamedPipeW: {error}");
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.clone()));
            }
            if first_instance {
                PipeAcceptError::StartupFailed(error)
            } else {
                PipeAcceptError::Transient(error)
            }
        })?;

        connect_event.reset_event().map_err(|error| {
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.clone()));
            }
            if first_instance {
                PipeAcceptError::StartupFailed(error)
            } else {
                PipeAcceptError::Transient(error)
            }
        })?;

        // SAFETY: `OVERLAPPED` is valid when zero-initialized with `hEvent` set to `connect_event`.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = connect_event.raw();
        // SAFETY: `handle` is a live `FILE_FLAG_OVERLAPPED` server pipe handle; when `ERROR_IO_PENDING`
        // is returned, `finish_pending_overlapped` cancels and awaits `GetOverlappedResult(..., 1)`
        // before `overlapped` or `handle` can be dropped.
        let connected = unsafe { ConnectNamedPipe(handle.raw(), &mut overlapped) } != 0;
        if connected {
            if let Some(ready) = ready {
                let _ = ready.send(Ok(()));
            }
            let pipe = OverlappedPipe::new(handle).map_err(PipeAcceptError::Transient)?;
            return Ok(PipeAcceptOutcome::Connected(pipe));
        }

        // SAFETY: `GetLastError` reads thread-local Win32 error state after `ConnectNamedPipe`.
        let err = unsafe { GetLastError() };
        match err {
            ERROR_PIPE_CONNECTED => {
                if let Some(ready) = ready {
                    let _ = ready.send(Ok(()));
                }
                let pipe = OverlappedPipe::new(handle).map_err(PipeAcceptError::Transient)?;
                Ok(PipeAcceptOutcome::Connected(pipe))
            }
            ERROR_IO_PENDING => {
                if let Some(ready) = ready {
                    let _ = ready.send(Ok(()));
                }
                let stop_event_raw = self.stop_event.as_ref().map(|event| event.raw());
                match finish_pending_overlapped(
                    handle.raw(),
                    connect_event.raw(),
                    &mut overlapped,
                    None,
                    stop_event_raw,
                    Some(stop),
                    Some(V7_ACCEPT_STOP_CHECK_MS),
                ) {
                    OverlappedOutcome::Completed(_) => {
                        let pipe =
                            OverlappedPipe::new(handle).map_err(PipeAcceptError::Transient)?;
                        Ok(PipeAcceptOutcome::Connected(pipe))
                    }
                    OverlappedOutcome::Stopped => Ok(PipeAcceptOutcome::Stopped),
                    OverlappedOutcome::Eof => Ok(PipeAcceptOutcome::ClientDisconnectedEarly),
                    OverlappedOutcome::TimedOut => Err(PipeAcceptError::Transient(
                        "ConnectNamedPipe unexpectedly timed out".into(),
                    )),
                    OverlappedOutcome::OsError(code)
                        if code == ERROR_NO_DATA
                            || code == ERROR_BROKEN_PIPE
                            || code == ERROR_PIPE_NOT_CONNECTED =>
                    {
                        Ok(PipeAcceptOutcome::ClientDisconnectedEarly)
                    }
                    OverlappedOutcome::OsError(code) => Err(PipeAcceptError::Transient(format!(
                        "ConnectNamedPipe failed: {code}"
                    ))),
                }
            }
            ERROR_NO_DATA | ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => {
                if let Some(ready) = ready {
                    let _ = ready.send(Ok(()));
                }
                Ok(PipeAcceptOutcome::ClientDisconnectedEarly)
            }
            other => {
                let error = format!("ConnectNamedPipe failed: {other}");
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error.clone()));
                }
                if first_instance {
                    return Err(PipeAcceptError::StartupFailed(error));
                }
                Err(PipeAcceptError::Transient(error))
            }
        }
    }
}

#[cfg(windows)]
pub(super) fn handle_pipe_stream(
    mut stream: OverlappedPipe,
    handler: &(dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync),
    stop: &AtomicBool,
    stop_handle: &NamedPipeStopHandle,
    idle_timeout: Duration,
    frame_timeout: Duration,
) {
    stream.set_write_timeout(Some(V7_FRAME_READ_TIMEOUT));
    loop {
        if stop.load(Ordering::SeqCst) || stop_handle.is_signaled() {
            break;
        }
        match read_server_pipe_message::<CorePipeRequest>(
            &mut stream,
            stop_handle,
            idle_timeout,
            frame_timeout,
        ) {
            Ok(Some(request)) => {
                if stop.load(Ordering::SeqCst) || stop_handle.is_signaled() {
                    break;
                }
                let result = dispatch_and_reply(&mut stream, request, handler, stop);
                if stop.load(Ordering::SeqCst) {
                    stop_handle.signal();
                }
                if result.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                stream.set_write_timeout(Some(V7_LINGER_CLOSE_TIMEOUT));
                report_protocol_violation(&mut stream, &error);
                break;
            }
        }
    }
}

pub(super) fn parse_core_bind(raw: Option<&str>) -> Result<std::net::SocketAddr, String> {
    let addr = match raw {
        Some(raw) => raw
            .parse::<std::net::SocketAddr>()
            .map_err(|error| format!("HLS_V7_CORE_BIND is invalid: {error}"))?,
        None => std::net::SocketAddr::from(([127, 0, 0, 1], V7_TCP_PORT)),
    };
    if !addr.ip().is_loopback() {
        return Err(format!(
            "HLS_V7_CORE_BIND must use a loopback address, got {addr}"
        ));
    }
    Ok(addr)
}

pub fn default_core_bind() -> Result<std::net::SocketAddr, String> {
    let configured = std::env::var("HLS_V7_CORE_BIND").ok();
    parse_core_bind(configured.as_deref())
}

pub fn serve_tcp_listener(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    handler: Arc<dyn Fn(CorePipeRequest) -> CorePipeResponse + Send + Sync>,
) -> Result<(), String> {
    let local_addr = listener
        .local_addr()
        .map_err(|error| format!("Core listener address: {error}"))?;
    if !local_addr.ip().is_loopback() {
        return Err(format!(
            "Core TCP listener requires loopback, got {local_addr}"
        ));
    }
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("Core listener nonblocking: {error}"))?;
    let slots = ConnectionSlots::new();
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let Some(slot) = slots.try_claim() else {
                    continue;
                };
                let handler = Arc::clone(&handler);
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    let _slot = slot;
                    let _ = stream.set_nonblocking(false);
                    let _ = handle_stream(stream, handler.as_ref(), &stop);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(format!("Core accept: {error}")),
        }
    }
    Ok(())
}
/// 收连接前的优雅收尾。
///
/// Windows 上 close() 一个接收缓冲区里还有没读掉的字节的 socket 会发 RST，
/// 把刚要送出去的错误帧一起冲掉——客户端于是看到"连接被重置"而不是那条
/// protocol_violation，等于白报。所以先把写端 shutdown 送出 FIN，再把对端
/// 残留的输入读丢掉，等对端自己收尾；等待上限 V7_LINGER_CLOSE_TIMEOUT，
/// 对端不配合也不会把这个线程挂住。
pub(super) fn linger_close(stream: &mut TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut sink = [0u8; 512];
    let deadline = std::time::Instant::now() + V7_LINGER_CLOSE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        if stream.set_read_timeout(Some(remaining)).is_err() {
            return;
        }
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

/// 收连接前把 framing 违规报给对端。
///
/// 读不出下一帧（超长、半截帧头、载荷不是 CorePipeRequest、读超时）时，以前是直接
/// 收连接：客户端只看到"对端没动静"，分不清是对端崩了还是"我发的东西对端不认"。
/// 后者是协议违规，报出来才定位得了。写不进去也无妨——连接本来就要收了。
pub(super) fn report_protocol_violation(stream: &mut impl Write, error: &str) {
    let _ = write_message(
        stream,
        &CorePipeResponse::Error {
            request_id: None,
            code: "protocol_violation".into(),
            message: error.to_string(),
        },
    );
}

// Stop after the write attempt so a disconnected caller cannot strand a prepared Core.
pub(super) fn dispatch_and_reply(
    writer: &mut impl Write,
    request: CorePipeRequest,
    handler: &dyn Fn(CorePipeRequest) -> CorePipeResponse,
    stop: &AtomicBool,
) -> Result<(), String> {
    let shutdown = matches!(
        request,
        CorePipeRequest::Command {
            command: CoreCommand::Shutdown,
            ..
        }
    );
    let response = handler(request);
    let result = write_message(writer, &response);
    if shutdown && matches!(response, CorePipeResponse::Events { .. }) {
        stop.store(true, Ordering::SeqCst);
    }
    result
}

pub(super) fn handle_stream(
    mut stream: TcpStream,
    handler: &dyn Fn(CorePipeRequest) -> CorePipeResponse,
    stop: &AtomicBool,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(V7_FRAME_READ_TIMEOUT));
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match read_server_tcp_message::<CorePipeRequest>(&mut stream) {
            Ok(Some(request)) => {
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                dispatch_and_reply(&mut stream, request, handler, stop)?;
            }
            Ok(None) => return Ok(()),
            Err(error) => {
                // 读不出下一帧（超长、半截帧头、载荷不是 CorePipeRequest、读超时）
                // 时，以前是直接 return Err：连接一关，客户端只看到"对端没动静"，
                // 分不清是对端崩了还是"我发的东西对端不认"。后者是协议违规，报出来
                // 才定位得了。
                report_protocol_violation(&mut stream, &error);
                linger_close(&mut stream);
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn handle_stream_with_timeouts(
    mut stream: TcpStream,
    handler: &dyn Fn(CorePipeRequest) -> CorePipeResponse,
    stop: &AtomicBool,
    idle_timeout: Duration,
    frame_timeout: Duration,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(frame_timeout));
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match read_server_tcp_message_with_timeouts::<CorePipeRequest>(
            &mut stream,
            idle_timeout,
            frame_timeout,
        ) {
            Ok(Some(request)) => {
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                dispatch_and_reply(&mut stream, request, handler, stop)?;
            }
            Ok(None) => return Ok(()),
            Err(error) => {
                // 读不出下一帧（超长、半截帧头、载荷不是 CorePipeRequest、读超时）
                // 时，以前是直接 return Err：连接一关，客户端只看到"对端没动静"，
                // 分不清是对端崩了还是"我发的东西对端不认"。后者是协议违规，报出来
                // 才定位得了。
                report_protocol_violation(&mut stream, &error);
                linger_close(&mut stream);
                return Err(error);
            }
        }
    }
}
