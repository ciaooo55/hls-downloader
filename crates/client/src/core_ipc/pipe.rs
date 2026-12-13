//! Windows 句柄和重叠 I/O 管道，服务端与客户端共用。

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(super) struct OwnedWinHandle(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: `OwnedWinHandle` owns a Win32 kernel event or named-pipe `HANDLE`; transferring exclusive
// handle ownership to another thread is supported by the Windows kernel.
unsafe impl Send for OwnedWinHandle {}
// SAFETY: Shared references to `OwnedWinHandle` only expose thread-safe kernel event signaling
// (`SetEvent`/`ResetEvent`) and raw handle inspection while `Drop` requires `&mut self`.
unsafe impl Sync for OwnedWinHandle {}

impl OwnedWinHandle {
    pub(super) fn from_raw(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<Self, String> {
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

    pub(super) fn new_manual_reset_event() -> Result<Self, String> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: Null security attributes and null name are valid optional inputs to `CreateEventW`
        // for creating an anonymous manual-reset (`bManualReset == 1`), initially non-signaled event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        Self::from_raw(handle).map_err(|error| format!("CreateEventW failed: {error}"))
    }

    pub(super) fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }

    pub(super) fn set_event(&self) {
        // SAFETY: `self.0` was validated non-null/non-`INVALID_HANDLE_VALUE` on construction and
        // remains open until `Drop`; `SetEvent` is thread-safe on manual-reset event handles.
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(self.0);
        }
    }

    pub(super) fn reset_event(&self) -> Result<(), String> {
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

pub(super) enum OverlappedOutcome {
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
pub(super) fn finish_pending_overlapped(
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

pub(super) struct OverlappedPipe {
    handle: OwnedWinHandle,
    io_event: OwnedWinHandle,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl OverlappedPipe {
    pub(super) fn new(handle: OwnedWinHandle) -> Result<Self, String> {
        let io_event = OwnedWinHandle::new_manual_reset_event()?;
        Ok(Self {
            handle,
            io_event,
            read_timeout: None,
            write_timeout: None,
        })
    }

    pub(super) fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    pub(super) fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    pub(super) fn read_once(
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

    pub(super) fn write_once(
        &mut self,
        buf: &[u8],
        deadline: Option<Instant>,
    ) -> OverlappedOutcome {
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

    pub(super) fn write_all_deadline(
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

    pub(super) fn write_message_deadline<T: Serialize>(
        &mut self,
        message: &T,
        deadline: Instant,
    ) -> Result<(), String> {
        let encoded = encode_message(message)?;
        self.write_all_deadline(&encoded, Some(deadline))
            .map_err(|error| format!("Core pipe write: {error}"))
    }

    pub(super) fn write_message_timeout<T: Serialize>(
        &mut self,
        message: &T,
        timeout: Duration,
    ) -> Result<(), String> {
        self.write_message_deadline(message, Instant::now() + timeout)
    }

    pub(super) fn read_message_deadline<T: for<'de> Deserialize<'de>>(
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

    pub(super) fn read_message_timeout<T: for<'de> Deserialize<'de>>(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<T>, String> {
        self.read_message_deadline(Instant::now() + timeout, Some(timeout))
    }
}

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
