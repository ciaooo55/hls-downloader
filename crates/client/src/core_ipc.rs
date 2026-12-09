//! Versioned named-pipe transport for the single resident v7 Core.
//!
//! Native Messaging and native UI must not open SQLite independently in the
//! final product. They connect to this service using a bounded little-endian
//! length frame carrying versioned JSON.

use crate::{CoreCommand, EventEnvelope, V7_PROTOCOL_NAME, V7_PROTOCOL_VERSION};
pub use hls_protocol::ipc::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// Clients keep pooled connections idle for at most 60 seconds. Keep the server
// bound finite without invalidating a connection that the client may still reuse.
const V7_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(120);
const V7_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(15);
const V7_HELLO_MIN_TIMEOUT: Duration = Duration::from_millis(1_500);
const V7_HELLO_MAX_TIMEOUT: Duration = Duration::from_millis(5_000);
// 报完协议违规后收连接前，等对端把残留输入收尾的最长时间。见 linger_close。
const V7_LINGER_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

fn hello_handshake_timeout(open_timeout: Duration) -> Duration {
    open_timeout.clamp(V7_HELLO_MIN_TIMEOUT, V7_HELLO_MAX_TIMEOUT)
}

// The UI activation listener stops through AtomicBool; Core also signals the
// manual-reset stop event to wake its accept loop immediately.
#[cfg(windows)]
const V7_ACCEPT_STOP_CHECK_MS: u32 = 50;

// 每连接一线程模型下的并发连接上限。命名管道在接收前等待槽位，
// TCP 对超限连接立即关闭；客户端连接过程受自身超时约束。
pub const MAX_IPC_CONNECTIONS: usize = 64;

struct ConnectionSlots {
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
struct ConnectionSlot(Arc<ConnectionSlots>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        self.0.freed.notify_one();
    }
}

pub fn v7_pipe_name() -> String {
    std::env::var("HLS_V7_PIPE").unwrap_or_else(|_| V7_PIPE_NAME.to_string())
}

/// Loopback TCP is the test/Linux transport. The Windows product talks on the
/// named pipe unless the v7 loopback environment opts back in.
pub fn tcp_loopback_enabled() -> bool {
    if cfg!(not(windows)) {
        return true;
    }
    std::env::var_os("HLS_V7_CORE_TCP").is_some() || std::env::var_os("HLS_V7_CORE_BIND").is_some()
}

fn read_message<T: for<'de> Deserialize<'de>>(reader: &mut impl Read) -> Result<Option<T>, String> {
    let mut header = [0u8; 4];
    let mut read = 0;
    while read < header.len() {
        let count = reader
            .read(&mut header[read..])
            .map_err(|error| format!("Core pipe read header: {error}"))?;
        if count == 0 {
            return if read == 0 {
                Ok(None)
            } else {
                Err("Core pipe closed in frame header".into())
            };
        }
        read += count;
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > V7_PIPE_MAX_FRAME {
        return Err("Core pipe frame too large".into());
    }
    let mut payload = vec![0u8; length];
    reader
        .read_exact(&mut payload)
        .map_err(|error| format!("Core pipe read payload: {error}"))?;
    let mut frame = header.to_vec();
    frame.extend_from_slice(&payload);
    decode_message(&frame).map(Some)
}

#[cfg(windows)]
struct OwnedWinHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: `OwnedWinHandle` owns a Win32 kernel event or named-pipe `HANDLE`; transferring exclusive
// handle ownership to another thread is supported by the Windows kernel.
unsafe impl Send for OwnedWinHandle {}
#[cfg(windows)]
// SAFETY: Shared references to `OwnedWinHandle` only expose thread-safe kernel event signaling
// (`SetEvent`/`ResetEvent`) and raw handle inspection while `Drop` requires `&mut self`.
unsafe impl Sync for OwnedWinHandle {}

#[cfg(windows)]
impl OwnedWinHandle {
    fn from_raw(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(format!(
                "invalid Win32 handle: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(Self(handle))
        }
    }

    fn new_manual_reset_event() -> Result<Self, String> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: Null security attributes and null name are valid optional inputs to `CreateEventW`
        // for creating an anonymous manual-reset (`bManualReset == 1`), initially non-signaled event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        Self::from_raw(handle).map_err(|error| format!("CreateEventW failed: {error}"))
    }

    fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }

    fn set_event(&self) {
        // SAFETY: `self.0` was validated non-null/non-`INVALID_HANDLE_VALUE` on construction and
        // remains open until `Drop`; `SetEvent` is thread-safe on manual-reset event handles.
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(self.0);
        }
    }

    fn reset_event(&self) -> Result<(), String> {
        // SAFETY: `self.0` is a live manual-reset event handle owned by `self`.
        let ok = unsafe { windows_sys::Win32::System::Threading::ResetEvent(self.0) };
        if ok == 0 {
            Err(format!(
                "ResetEvent failed: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(())
        }
    }
}

#[cfg(windows)]
impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self` is the sole owner of `self.0` and all pending overlapped operations
            // using it complete before `OverlappedPipe`/`NamedPipeServer` drops `OwnedWinHandle`.
            unsafe {
                CloseHandle(self.0);
            }
        }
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

    fn is_signaled(&self) -> bool {
        self.signaled.load(Ordering::SeqCst)
    }

    fn event_raw(&self) -> Option<windows_sys::Win32::Foundation::HANDLE> {
        self.event.as_ref().map(|event| event.raw())
    }
}

#[cfg(windows)]
enum OverlappedOutcome {
    Completed(u32),
    TimedOut,
    Stopped,
    Eof,
    OsError(u32),
}

/// Completes a pending Win32 overlapped operation (`ERROR_IO_PENDING`), enforcing
/// strict cancellation safety: whenever a wait times out, stops, or fails, this
/// function ALWAYS calls `CancelIoEx` followed by `GetOverlappedResult(..., TRUE)`
/// before returning so the kernel never touches stack `OVERLAPPED` or I/O buffers
/// after they are dropped.
#[cfg(windows)]
fn finish_pending_overlapped(
    handle: windows_sys::Win32::Foundation::HANDLE,
    io_event: windows_sys::Win32::Foundation::HANDLE,
    overlapped: &mut windows_sys::Win32::System::IO::OVERLAPPED,
    deadline: Option<Instant>,
    stop_event: Option<windows_sys::Win32::Foundation::HANDLE>,
    stop_flag: Option<&AtomicBool>,
    poll_interval_ms: Option<u32>,
) -> OverlappedOutcome {
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_BROKEN_PIPE, ERROR_MORE_DATA, ERROR_OPERATION_ABORTED,
        ERROR_PIPE_NOT_CONNECTED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        WaitForMultipleObjects, WaitForSingleObject, INFINITE,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult};

    let mut cancel_reason: Option<OverlappedOutcome> = None;

    loop {
        if stop_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            cancel_reason = Some(OverlappedOutcome::Stopped);
            break;
        }

        let wait_ms = match deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    cancel_reason = Some(OverlappedOutcome::TimedOut);
                    break;
                }
                let remaining = dl.saturating_duration_since(now);
                let rem_ms = remaining.as_millis().max(1).min((INFINITE - 1) as u128) as u32;
                match poll_interval_ms {
                    Some(poll) => rem_ms.min(poll),
                    None => rem_ms,
                }
            }
            None => poll_interval_ms.unwrap_or(INFINITE),
        };

        let wait_result = match stop_event {
            Some(stop_h) => {
                let handles = [io_event, stop_h];
                // SAFETY: Both `io_event` and `stop_h` are live manual-reset event handles owned
                // by the caller/stop-handle for the duration of this call, and `handles` has len 2.
                unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, wait_ms) }
            }
            // SAFETY: `io_event` is a live manual-reset event handle owned by the caller.
            None => unsafe { WaitForSingleObject(io_event, wait_ms) },
        };

        if wait_result == WAIT_OBJECT_0 {
            break;
        }
        if stop_event.is_some() && wait_result == WAIT_OBJECT_0 + 1 {
            cancel_reason = Some(OverlappedOutcome::Stopped);
            break;
        }
        if wait_result == WAIT_TIMEOUT {
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    cancel_reason = Some(OverlappedOutcome::TimedOut);
                    break;
                }
            }
            continue;
        }
        if wait_result == WAIT_FAILED {
            // SAFETY: `GetLastError` reads thread-local Win32 error state without pointer arguments.
            let err = unsafe { GetLastError() };
            cancel_reason = Some(OverlappedOutcome::OsError(err));
            break;
        }
        cancel_reason = Some(OverlappedOutcome::OsError(wait_result));
        break;
    }

    if cancel_reason.is_some() {
        // SAFETY: `handle` is the live overlapped pipe handle and `overlapped` points to the exact
        // `OVERLAPPED` structure passed to the in-flight `ReadFile`/`WriteFile`/`ConnectNamedPipe`.
        unsafe {
            CancelIoEx(handle, overlapped);
        }
    }

    let mut transferred = 0u32;
    // SAFETY: Passing `bWait = 1` (`TRUE`) blocks until the kernel completes the overlapped IRP
    // (whether naturally or via `CancelIoEx` above), guaranteeing the kernel never accesses stack
    // `overlapped` or caller I/O buffers after `finish_pending_overlapped` returns.
    let ok = unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, 1) };
    if ok != 0 {
        if matches!(cancel_reason, Some(OverlappedOutcome::Stopped)) {
            return OverlappedOutcome::Stopped;
        }
        return OverlappedOutcome::Completed(transferred);
    }

    // SAFETY: `GetLastError` reads thread-local Win32 error state after `GetOverlappedResult`.
    let err = unsafe { GetLastError() };
    if err == ERROR_MORE_DATA {
        if matches!(cancel_reason, Some(OverlappedOutcome::Stopped)) {
            return OverlappedOutcome::Stopped;
        }
        return OverlappedOutcome::Completed(transferred);
    }
    if err == ERROR_OPERATION_ABORTED {
        if let Some(reason) = cancel_reason {
            return reason;
        }
    }
    if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
        return OverlappedOutcome::Eof;
    }
    OverlappedOutcome::OsError(err)
}

#[cfg(windows)]
struct OverlappedPipe {
    handle: OwnedWinHandle,
    io_event: OwnedWinHandle,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

#[cfg(windows)]
impl OverlappedPipe {
    fn new(handle: OwnedWinHandle) -> Result<Self, String> {
        let io_event = OwnedWinHandle::new_manual_reset_event()?;
        Ok(Self {
            handle,
            io_event,
            read_timeout: None,
            write_timeout: None,
        })
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    fn read_once(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
        stop_handle: Option<&NamedPipeStopHandle>,
    ) -> OverlappedOutcome {
        use windows_sys::Win32::Foundation::{
            GetLastError, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA,
            ERROR_PIPE_NOT_CONNECTED,
        };
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

        if buf.is_empty() {
            return OverlappedOutcome::Completed(0);
        }
        if stop_handle.is_some_and(NamedPipeStopHandle::is_signaled) {
            return OverlappedOutcome::Stopped;
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                return OverlappedOutcome::TimedOut;
            }
        }
        if self.io_event.reset_event().is_err() {
            // SAFETY: `GetLastError` reads thread-local Win32 error state after `ResetEvent`.
            return OverlappedOutcome::OsError(unsafe { GetLastError() });
        }

        // SAFETY: `OVERLAPPED` is a plain C struct valid when zero-initialized with `hEvent` bound
        // to `self.io_event` (uniquely used via `&mut self`).
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.io_event.raw();
        let to_read = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `self.handle` is a live `FILE_FLAG_OVERLAPPED` pipe handle, `buf` is writable for
        // `to_read` bytes, `lpNumberOfBytesRead` is null as recommended for overlapped I/O, and
        // both `buf` and `overlapped` stay alive until synchronous completion or `finish_pending_overlapped`
        // awaits kernel IRP completion via `GetOverlappedResult(..., 1)`.
        let ok = unsafe {
            ReadFile(
                self.handle.raw(),
                buf.as_mut_ptr(),
                to_read,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        if ok != 0 {
            let mut transferred = 0u32;
            // SAFETY: `ReadFile` completed synchronously on `self.handle` with `overlapped`.
            let got =
                unsafe { GetOverlappedResult(self.handle.raw(), &overlapped, &mut transferred, 1) };
            if got != 0 {
                return OverlappedOutcome::Completed(transferred);
            }
            // SAFETY: `GetLastError` reads thread-local Win32 error state.
            let err = unsafe { GetLastError() };
            if err == ERROR_MORE_DATA {
                return OverlappedOutcome::Completed(transferred);
            }
            if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
                return OverlappedOutcome::Eof;
            }
            return OverlappedOutcome::OsError(err);
        }

        // SAFETY: `GetLastError` reads thread-local Win32 error state immediately after `ReadFile`.
        let err = unsafe { GetLastError() };
        match err {
            ERROR_IO_PENDING => finish_pending_overlapped(
                self.handle.raw(),
                self.io_event.raw(),
                &mut overlapped,
                deadline,
                stop_handle.and_then(NamedPipeStopHandle::event_raw),
                None,
                None,
            ),
            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => OverlappedOutcome::Eof,
            ERROR_MORE_DATA => {
                let mut transferred = 0u32;
                // SAFETY: `ERROR_MORE_DATA` indicates synchronous partial completion; `bWait = 1`
                // reads the completed byte count from `overlapped`.
                let _ = unsafe {
                    GetOverlappedResult(self.handle.raw(), &overlapped, &mut transferred, 1)
                };
                OverlappedOutcome::Completed(transferred)
            }
            other => OverlappedOutcome::OsError(other),
        }
    }

    fn write_once(&mut self, buf: &[u8], deadline: Option<Instant>) -> OverlappedOutcome {
        use windows_sys::Win32::Foundation::{
            GetLastError, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA,
            ERROR_PIPE_NOT_CONNECTED,
        };
        use windows_sys::Win32::Storage::FileSystem::WriteFile;
        use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

        if buf.is_empty() {
            return OverlappedOutcome::Completed(0);
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                return OverlappedOutcome::TimedOut;
            }
        }
        if self.io_event.reset_event().is_err() {
            // SAFETY: `GetLastError` reads thread-local Win32 error state after `ResetEvent`.
            return OverlappedOutcome::OsError(unsafe { GetLastError() });
        }

        // SAFETY: `OVERLAPPED` is a plain C struct valid when zero-initialized with `hEvent` bound
        // to `self.io_event` (uniquely used via `&mut self`).
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.io_event.raw();
        let to_write = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `self.handle` is a live `FILE_FLAG_OVERLAPPED` pipe handle, `buf` is readable for
        // `to_write` bytes, and both `buf` and `overlapped` outlive the kernel IRP via either
        // synchronous completion or `finish_pending_overlapped`'s `GetOverlappedResult(..., 1)`.
        let ok = unsafe {
            WriteFile(
                self.handle.raw(),
                buf.as_ptr(),
                to_write,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        if ok != 0 {
            let mut transferred = 0u32;
            // SAFETY: `WriteFile` completed synchronously on `self.handle` with `overlapped`.
            let got =
                unsafe { GetOverlappedResult(self.handle.raw(), &overlapped, &mut transferred, 1) };
            if got != 0 {
                return OverlappedOutcome::Completed(transferred);
            }
            // SAFETY: `GetLastError` reads thread-local Win32 error state.
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED || err == ERROR_NO_DATA {
                return OverlappedOutcome::Eof;
            }
            return OverlappedOutcome::OsError(err);
        }

        // SAFETY: `GetLastError` reads thread-local Win32 error state immediately after `WriteFile`.
        let err = unsafe { GetLastError() };
        match err {
            ERROR_IO_PENDING => finish_pending_overlapped(
                self.handle.raw(),
                self.io_event.raw(),
                &mut overlapped,
                deadline,
                None,
                None,
                None,
            ),
            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA => OverlappedOutcome::Eof,
            other => OverlappedOutcome::OsError(other),
        }
    }

    fn write_all_deadline(
        &mut self,
        data: &[u8],
        deadline: Option<Instant>,
    ) -> std::io::Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            match self.write_once(&data[offset..], deadline) {
                OverlappedOutcome::Completed(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "Core pipe write returned zero bytes",
                    ));
                }
                OverlappedOutcome::Completed(written) => offset += written as usize,
                OverlappedOutcome::Eof => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "Core pipe closed",
                    ));
                }
                OverlappedOutcome::TimedOut => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Core pipe write timed out",
                    ));
                }
                OverlappedOutcome::Stopped => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "Core pipe stopped",
                    ));
                }
                OverlappedOutcome::OsError(code) => {
                    return Err(std::io::Error::from_raw_os_error(code as i32));
                }
            }
        }
        Ok(())
    }

    fn write_message_deadline<T: Serialize>(
        &mut self,
        message: &T,
        deadline: Instant,
    ) -> Result<(), String> {
        let encoded = encode_message(message)?;
        self.write_all_deadline(&encoded, Some(deadline))
            .map_err(|error| format!("Core pipe write: {error}"))
    }

    fn write_message_timeout<T: Serialize>(
        &mut self,
        message: &T,
        timeout: Duration,
    ) -> Result<(), String> {
        self.write_message_deadline(message, Instant::now() + timeout)
    }

    fn read_message_deadline<T: for<'de> Deserialize<'de>>(
        &mut self,
        deadline: Instant,
        timeout_budget: Option<Duration>,
    ) -> Result<Option<T>, String> {
        let timeout_error = || match timeout_budget {
            Some(timeout) => format!("Core pipe read timed out after {} ms", timeout.as_millis()),
            None => "Core pipe read timed out (deadline exceeded)".into(),
        };
        let mut header = [0u8; 4];
        let mut offset = 0;
        while offset < header.len() {
            match self.read_once(&mut header[offset..], Some(deadline), None) {
                OverlappedOutcome::Completed(0) | OverlappedOutcome::Eof => {
                    return if offset == 0 {
                        Ok(None)
                    } else {
                        Err("Core pipe closed in frame header".into())
                    };
                }
                OverlappedOutcome::Completed(count) => offset += count as usize,
                OverlappedOutcome::TimedOut => return Err(timeout_error()),
                OverlappedOutcome::Stopped => return Ok(None),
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
        let mut payload = vec![0u8; length];
        let mut offset = 0;
        while offset < length {
            match self.read_once(&mut payload[offset..], Some(deadline), None) {
                OverlappedOutcome::Completed(0) | OverlappedOutcome::Eof => {
                    return Err("Core pipe closed during frame payload".into());
                }
                OverlappedOutcome::Completed(count) => offset += count as usize,
                OverlappedOutcome::TimedOut => return Err(timeout_error()),
                OverlappedOutcome::Stopped => return Ok(None),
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

    fn read_message_timeout<T: for<'de> Deserialize<'de>>(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<T>, String> {
        self.read_message_deadline(Instant::now() + timeout, Some(timeout))
    }
}

#[cfg(windows)]
impl Read for OverlappedPipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let deadline = self.read_timeout.map(|timeout| Instant::now() + timeout);
        match self.read_once(buf, deadline, None) {
            OverlappedOutcome::Completed(count) => Ok(count as usize),
            OverlappedOutcome::Eof | OverlappedOutcome::Stopped => Ok(0),
            OverlappedOutcome::TimedOut => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Core pipe read timed out",
            )),
            OverlappedOutcome::OsError(code) => Err(std::io::Error::from_raw_os_error(code as i32)),
        }
    }
}

#[cfg(windows)]
impl Write for OverlappedPipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let deadline = self.write_timeout.map(|timeout| Instant::now() + timeout);
        match self.write_once(buf, deadline) {
            OverlappedOutcome::Completed(count) => Ok(count as usize),
            OverlappedOutcome::Eof => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "Core pipe closed",
            )),
            OverlappedOutcome::TimedOut => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Core pipe write timed out",
            )),
            OverlappedOutcome::Stopped => Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Core pipe stopped",
            )),
            OverlappedOutcome::OsError(code) => Err(std::io::Error::from_raw_os_error(code as i32)),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        let deadline = self.write_timeout.map(|timeout| Instant::now() + timeout);
        self.write_all_deadline(buf, deadline)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // Overlapped WriteFile already commits bytes into the kernel pipe buffer;
        // do not call synchronous FlushFileBuffers, which blocks until the peer reads.
        Ok(())
    }
}

#[cfg(windows)]
fn read_server_pipe_message<T: for<'de> Deserialize<'de>>(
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

fn read_server_tcp_message<T: for<'de> Deserialize<'de>>(
    stream: &mut TcpStream,
) -> Result<Option<T>, String> {
    read_server_tcp_message_with_timeouts(stream, V7_IDLE_READ_TIMEOUT, V7_FRAME_READ_TIMEOUT)
}

fn read_server_tcp_message_with_timeouts<T: for<'de> Deserialize<'de>>(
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

fn write_message<T: Serialize>(writer: &mut impl Write, message: &T) -> Result<(), String> {
    writer
        .write_all(&encode_message(message)?)
        .and_then(|_| writer.flush())
        .map_err(|error| format!("Core pipe write: {error}"))
}

#[cfg(windows)]
struct OwnerPipeSd(*mut core::ffi::c_void);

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
fn owner_pipe_sd() -> Option<OwnerPipeSd> {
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
enum PipeAcceptOutcome {
    Connected(OverlappedPipe),
    ClientDisconnectedEarly,
    Stopped,
}

#[cfg(windows)]
enum PipeAcceptError {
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
    fn with_timeouts(mut self, idle_read_timeout: Duration, frame_read_timeout: Duration) -> Self {
        self.idle_read_timeout = idle_read_timeout;
        self.frame_read_timeout = frame_read_timeout;
        self
    }

    #[cfg(test)]
    fn claimed_slots(&self) -> usize {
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
fn handle_pipe_stream(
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

#[cfg(windows)]
fn token_user_sid(token: windows_sys::Win32::Foundation::HANDLE) -> Option<Vec<u8>> {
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
static VERIFIED_CORE_SERVER_PID: AtomicU32 = AtomicU32::new(0);

/// The Core process this client last connected to over the named pipe, after verifying it
/// runs as the current user. `None` before a pipe connection or over TCP loopback.
pub fn verified_core_server_pid() -> Option<u32> {
    match VERIFIED_CORE_SERVER_PID.load(Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

#[cfg(windows)]
fn verify_pipe_server_owner(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<(), String> {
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

fn validate_client_response(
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

#[cfg(windows)]
fn checked_wide(value: &str) -> Result<Vec<u16>, &'static str> {
    if value.is_empty() || value.contains('\0') {
        return Err("pipe name is empty or contains interior NUL");
    }
    use std::os::windows::ffi::OsStrExt;
    Ok(std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect())
}

pub fn hello_request() -> CorePipeRequest {
    CorePipeRequest::Hello {
        protocol: V7_PROTOCOL_NAME.into(),
        version: V7_PROTOCOL_VERSION,
    }
}

pub const V7_TCP_PORT: u16 = 18765;

fn parse_core_bind(raw: Option<&str>) -> Result<std::net::SocketAddr, String> {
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
fn linger_close(stream: &mut TcpStream) {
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
fn report_protocol_violation(stream: &mut impl Write, error: &str) {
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
fn dispatch_and_reply(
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

fn handle_stream(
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
fn handle_stream_with_timeouts(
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

pub struct CoreIpcClient {
    transport: IpcTransport,
}

enum IpcTransport {
    Tcp(TcpStream),
    #[cfg(windows)]
    Pipe(OverlappedPipe),
    Closed,
}

fn client_request_read_timeout(request: &CorePipeRequest) -> Duration {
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
fn store_setting_response(response: CorePipeResponse) -> Result<(), String> {
    match response {
        CorePipeResponse::Settings { .. } | CorePipeResponse::Events { .. } => Ok(()),
        CorePipeResponse::Error { message, .. } => Err(message),
        other => Err(format!("unexpected store-setting response: {other:?}")),
    }
}

fn store_credential_response(response: CorePipeResponse) -> Result<(), String> {
    match response {
        CorePipeResponse::Credential {
            protected_blob: Some(_),
            ..
        } => Ok(()),
        CorePipeResponse::Error { message, .. } => Err(message),
        other => Err(format!("unexpected store-credential response: {other:?}")),
    }
}

fn save_handoff_response(response: CorePipeResponse) -> Result<(), String> {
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
    fn connect_pipe_timeout(name: &str, timeout_ms: u32) -> Result<Self, String> {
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
    fn paged_snapshot_state(&mut self) -> Result<(Vec<crate::TaskSnapshot>, u64), String> {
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

#[cfg(test)]
mod tests;
