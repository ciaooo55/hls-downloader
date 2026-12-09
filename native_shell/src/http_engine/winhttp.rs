use super::{Body, EngineError, Job};
use crate::win_reg::wide;
use std::io::Read;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetStatusCallback, WinHttpSetTimeouts,
    WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
    WINHTTP_ASYNC_RESULT, WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE,
    WINHTTP_CALLBACK_FLAG_READ_COMPLETE, WINHTTP_CALLBACK_FLAG_REQUEST_ERROR,
    WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE, WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
    WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE, WINHTTP_CALLBACK_STATUS_READ_COMPLETE,
    WINHTTP_CALLBACK_STATUS_REQUEST_ERROR, WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE,
    WINHTTP_DISABLE_COOKIES, WINHTTP_FLAG_ASYNC, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_CONTEXT_VALUE,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
    WINHTTP_PROTOCOL_FLAG_HTTP2, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_RAW_HEADERS_CRLF,
    WINHTTP_QUERY_STATUS_CODE,
};

// WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY (stable WinHTTP ABI value).
const SYSTEM_PROXY_ACCESS_TYPE: u32 = 4;

#[derive(Default)]
struct RequestStatus {
    completed: Option<Result<u32, u32>>,
    closed: bool,
}

#[derive(Default)]
struct RequestSignal {
    status: Mutex<RequestStatus>,
    pulse: Condvar,
}

/// # Safety
/// Invoked by WinHTTP on async request notifications. When `context != 0`, `context`
/// must be a pointer produced by `Arc::into_raw` for `RequestSignal` that remains
/// valid until the terminal `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING` callback consumes it.
unsafe extern "system" fn status_callback(
    _handle: *mut core::ffi::c_void,
    context: usize,
    notification: u32,
    information: *mut core::ffi::c_void,
    length: u32,
) {
    if context == 0 {
        return;
    }
    let signal = &*(context as *const RequestSignal);
    {
        let mut status = signal
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match notification {
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
            | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => {
                status.completed = Some(Ok(0));
            }
            WINHTTP_CALLBACK_STATUS_READ_COMPLETE => status.completed = Some(Ok(length)),
            WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
                let code = if information.is_null() {
                    0
                } else {
                    (*(information as *const WINHTTP_ASYNC_RESULT)).dwError
                };
                status.completed = Some(Err(code));
            }
            WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING => status.closed = true,
            _ => return,
        }
        signal.pulse.notify_all();
    }
    if notification == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // WinHTTP 的最后一次通知释放其专用引用；请求所有者另持一份引用。
        drop(Arc::from_raw(context as *const RequestSignal));
    }
}

pub struct WinHttpBody {
    connect: *mut core::ffi::c_void,
    request: *mut core::ffi::c_void,
    recycle_connect: bool,
    connect_key: String,
    signal: Option<Arc<RequestSignal>>,
    control: PathBuf,
    pub(super) range_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(super) outer_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
}

// SAFETY: WinHTTP `HINTERNET` handles have no thread affinity, `&mut self` serializes
// `Read::read` and `Drop::drop` on the owning thread, and callback synchronization uses
// `Arc<RequestSignal>` (`Mutex` + `Condvar`).
unsafe impl Send for WinHttpBody {}

impl Drop for WinHttpBody {
    fn drop(&mut self) {
        // Enforce strict child-before-parent WinHTTP handle teardown:
        // 1) close `request` and wait for `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING`,
        // 2) recycle or close `connect`, while process-global `session` outlives both.
        self.close_request();
        if !self.connect.is_null() {
            if self.recycle_connect && put_connect(&self.connect_key, self.connect) {
                self.connect = null_mut();
            } else {
                // SAFETY: `self.request` has already finished closing above, and
                // `self.connect` is an owned WinHTTP connection handle closed once.
                unsafe {
                    WinHttpCloseHandle(self.connect);
                }
                self.connect = null_mut();
            }
        }
    }
}

impl WinHttpBody {
    fn close_request(&mut self) {
        if self.request.is_null() {
            return;
        }
        // SAFETY: `self.request` is an owned WinHTTP request handle; `std::mem::replace`
        // nulls it before `WinHttpCloseHandle` so it can never be closed twice.
        unsafe {
            WinHttpCloseHandle(std::mem::replace(&mut self.request, null_mut()));
        }
        if let Some(signal) = &self.signal {
            // 取消异步 I/O 后仍须等最终关闭通知，才能释放正在使用的读写缓冲区。
            let mut status = signal
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            while !status.closed {
                status = signal
                    .pulse
                    .wait(status)
                    .unwrap_or_else(|error| error.into_inner());
            }
        }
    }

    fn wait(&self, operation: &str) -> Result<u32, EngineError> {
        let signal = self.signal.as_ref().ok_or_else(|| {
            EngineError::Failed(format!("{operation}: missing WinHTTP callback signal"))
        })?;
        let mut status = signal
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(result) = status.completed.take() {
                return result.map_err(|code| EngineError::Failed(format!("{operation} {code}")));
            }
            // 已完成的读直接返回；仅网络仍在等待时检查控制，且不持回调锁做文件 I/O。
            drop(status);
            super::check_transfer_control_with_outer(
                &self.control,
                self.range_stop.as_deref(),
                self.outer_stop.as_deref(),
            )?;
            status = signal
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if status.completed.is_none() {
                status = signal
                    .pulse
                    .wait_timeout(status, Duration::from_millis(100))
                    .unwrap_or_else(|error| error.into_inner())
                    .0;
            }
        }
    }
}

impl Read for WinHttpBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.request.is_null() {
            return Ok(0);
        }
        // SAFETY: `self.request` is a live async WinHTTP request handle, and `buf`
        // remains exclusively borrowed and pinned on this stack frame until either
        // `READ_COMPLETE` arrives in `self.wait` or `AbortReadGuard` closes the handle
        // and waits for `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING`.
        let ok = unsafe {
            WinHttpReadData(
                self.request,
                buf.as_mut_ptr() as *mut _,
                buf.len().min(u32::MAX as usize) as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: Reads the calling thread's Win32 error immediately after `WinHttpReadData`.
            let code = unsafe { GetLastError() };
            return Err(std::io::Error::other(format!("WinHttpReadData {code}")));
        }
        struct AbortReadGuard<'a>(&'a mut WinHttpBody);
        impl Drop for AbortReadGuard<'_> {
            fn drop(&mut self) {
                self.0.recycle_connect = false;
                self.0.close_request();
            }
        }
        let guard = AbortReadGuard(self);
        match guard.0.wait("WinHttpReadData") {
            Ok(got) => {
                std::mem::forget(guard);
                Ok((got as usize).min(buf.len()))
            }
            Err(error) => {
                drop(guard);
                Err(std::io::Error::other(error.to_string()))
            }
        }
    }
}

fn cached_session(proxy: &str) -> Result<*mut core::ffi::c_void, EngineError> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    if proxy.contains('\0') {
        return Err(EngineError::Failed("invalid WinHTTP proxy".into()));
    }
    static CACHE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache
        .lock()
        .map_err(|_| EngineError::Failed("winhttp session lock".into()))?;
    if let Some(handle) = map.get(proxy) {
        return Ok(*handle as *mut core::ffi::c_void);
    }
    let ua = wide(super::CHROME_UA);
    let empty = [0u16];
    // SAFETY: `ua`, `proxy_wide`, and `empty` are valid NUL-terminated UTF-16 buffers
    // without interior NULs; the resulting session `HINTERNET` is configured before
    // publication and retained in `CACHE` for the lifetime of the process so it always
    // outlives child `connect` and `request` handles.
    unsafe {
        let session = match super::proxy_route(proxy)? {
            super::ProxyRoute::Direct => WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                null_mut(),
                null_mut(),
                WINHTTP_FLAG_ASYNC,
            ),
            super::ProxyRoute::System => WinHttpOpen(
                ua.as_ptr(),
                SYSTEM_PROXY_ACCESS_TYPE,
                null_mut(),
                null_mut(),
                WINHTTP_FLAG_ASYNC,
            ),
            super::ProxyRoute::Manual(proxy_url) => {
                let proxy_wide = wide(proxy_url);
                WinHttpOpen(
                    ua.as_ptr(),
                    WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                    proxy_wide.as_ptr(),
                    empty.as_ptr(),
                    WINHTTP_FLAG_ASYNC,
                )
            }
        };
        if session.is_null() {
            return Err(EngineError::Failed(format!(
                "WinHttpOpen {}",
                GetLastError()
            )));
        }
        let _ = WinHttpSetTimeouts(session, 15_000, 15_000, 30_000, 60_000);
        let mut http2 = WINHTTP_PROTOCOL_FLAG_HTTP2;
        let _ = WinHttpSetOption(
            session,
            WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
            &mut http2 as *mut u32 as *mut _,
            std::mem::size_of_val(&http2) as u32,
        );
        map.insert(proxy.to_string(), session as usize);
        Ok(session)
    }
}

fn connect_pool() -> &'static std::sync::Mutex<super::IdleHandlePool> {
    use std::sync::{Mutex, OnceLock};
    static POOL: OnceLock<Mutex<super::IdleHandlePool>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(super::IdleHandlePool::default()))
}

fn take_connect(key: &str) -> Option<*mut core::ffi::c_void> {
    connect_pool()
        .lock()
        .ok()
        .and_then(|mut pool| pool.take(key))
        .map(|handle| handle as *mut core::ffi::c_void)
}

fn put_connect(key: &str, handle: *mut core::ffi::c_void) -> bool {
    if handle.is_null() {
        return false;
    }
    connect_pool()
        .lock()
        .ok()
        .is_some_and(|mut pool| pool.put(key.to_string(), handle as usize))
}

pub fn get(
    job: &Job,
    url: &str,
    range: Option<&str>,
    destinations: &[std::net::SocketAddr],
) -> Result<super::FetchResult, EngineError> {
    let mut addresses = destinations.iter().map(|addr| addr.ip());
    let mut result = get_at(job, url, range, addresses.next());
    for address in addresses {
        // An unreachable address failed before a request was delivered.
        if !matches!(&result, Err(EngineError::Failed(message)) if message == "WinHttpSendRequest 12029")
        {
            break;
        }
        result = get_at(job, url, range, Some(address));
    }
    result
}

fn get_at(
    job: &Job,
    url: &str,
    range: Option<&str>,
    address: Option<std::net::IpAddr>,
) -> Result<super::FetchResult, EngineError> {
    super::check_job_control(job)?;
    let parsed = super::parse_http_url(url)?;
    // 必须先于 body 声明，错误返回时先取消并关闭请求，再释放异步发送缓冲区。
    let mut request_body = super::post_body(job)?;
    let request_body_len = u32::try_from(request_body.len())
        .map_err(|_| EngineError::Failed("HTTP request body exceeds WinHTTP limit".into()))?;
    // SAFETY: `session` is a live process-cached `HINTERNET`; `WinHttpBody` takes
    // immediate RAII ownership of `connect` and `request` so any early error closes
    // `request` (synchronizing with `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING` once
    // `WINHTTP_OPTION_CONTEXT_VALUE` is set) before closing `connect` and before
    // `request_body` drops. All wide strings and option stack variables outlive their
    // respective WinHTTP calls.
    unsafe {
        let proxy = job.proxy.trim();
        // When system proxy resolved DIRECT and NetworkScope pinned target IPs,
        // bind to the NO_PROXY session so WinHTTP connects directly to `address`
        // without a TOCTOU PAC re-evaluation or bypassing resolution pinning.
        let session_proxy = if address.is_some()
            && matches!(super::proxy_route(proxy)?, super::ProxyRoute::System)
        {
            crate::net_policy::DIRECT_PROXY_SENTINEL
        } else {
            proxy
        };
        let session = cached_session(session_proxy)?;
        let mut connect_key = super::origin_connect_key(session_proxy, &parsed.host, parsed.port);
        if let Some(ip) = address {
            connect_key.push_str(&format!("|{ip}"));
        }
        let connect = take_connect(&connect_key).unwrap_or_else(|| {
            WinHttpConnect(
                session,
                wide(&super::uri_host(&parsed.host)).as_ptr(),
                parsed.port,
                0,
            )
        });
        if connect.is_null() {
            return Err(EngineError::Failed(format!(
                "WinHttpConnect {}",
                GetLastError()
            )));
        }
        let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { 0 };
        let request = WinHttpOpenRequest(
            connect,
            wide(super::request_method(job)).as_ptr(),
            wide(&parsed.path).as_ptr(),
            null_mut(),
            null_mut(),
            null_mut(),
            flags,
        );
        if request.is_null() {
            WinHttpCloseHandle(connect);
            return Err(EngineError::Failed(format!(
                "WinHttpOpenRequest {}",
                GetLastError()
            )));
        }
        let mut body = WinHttpBody {
            connect,
            request,
            recycle_connect: false,
            connect_key,
            signal: None,
            control: job.control.clone(),
            range_stop: job.range_stop.clone(),
            outer_stop: super::current_range_outer_stop(),
        };
        let previous = WinHttpSetStatusCallback(
            request,
            Some(status_callback),
            WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
                | WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
                | WINHTTP_CALLBACK_FLAG_READ_COMPLETE
                | WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
                | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
            0,
        );
        if previous.is_some_and(|callback| callback as usize == usize::MAX) {
            return Err(EngineError::Failed(format!(
                "WinHttpSetStatusCallback {}",
                GetLastError()
            )));
        }
        if let Some(address) = address {
            let mut name = wide(&address.to_string());
            // Pinning the vetted address needs Windows 10 21H1+; older systems
            // reject the option, and WinHTTP then resolves the host itself.
            if WinHttpSetOption(
                request,
                windows_sys::Win32::Networking::WinHttp::WINHTTP_OPTION_RESOLUTION_HOSTNAME,
                name.as_mut_ptr().cast(),
                ((name.len() - 1) * 2) as u32,
            ) == 0
            {
                let error = GetLastError();
                static RESOLUTION_PIN_UNSUPPORTED: std::sync::Once = std::sync::Once::new();
                RESOLUTION_PIN_UNSUPPORTED.call_once(|| {
                    eprintln!(
                        "WinHTTP cannot pin resolved addresses (error {error}); continuing with system DNS resolution"
                    );
                });
            }
        }
        let signal = Arc::new(RequestSignal::default());
        let mut context = Arc::into_raw(Arc::clone(&signal)) as usize;
        if WinHttpSetOption(
            request,
            WINHTTP_OPTION_CONTEXT_VALUE,
            &mut context as *mut _ as *mut _,
            std::mem::size_of_val(&context) as u32,
        ) == 0
        {
            let error = GetLastError();
            drop(Arc::from_raw(context as *const RequestSignal));
            return Err(EngineError::Failed(format!(
                "WinHttpSetOption context {error}"
            )));
        }
        body.signal = Some(signal);
        // Cached sessions span tasks. Only the current task may supply cookies.
        let mut disabled = WINHTTP_DISABLE_COOKIES;
        if WinHttpSetOption(
            request,
            WINHTTP_OPTION_DISABLE_FEATURE,
            &mut disabled as *mut _ as *mut _,
            std::mem::size_of_val(&disabled) as u32,
        ) == 0
        {
            return Err(EngineError::Failed(format!(
                "WinHttpSetOption cookies {}",
                GetLastError()
            )));
        }
        let mut policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        if WinHttpSetOption(
            request,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &mut policy as *mut _ as *mut _,
            std::mem::size_of_val(&policy) as u32,
        ) == 0
        {
            let err = GetLastError();
            return Err(EngineError::Failed(format!(
                "WinHttpSetOption redirect {err}"
            )));
        }
        let mut http2 = WINHTTP_PROTOCOL_FLAG_HTTP2;
        let _ = WinHttpSetOption(
            request,
            WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
            &mut http2 as *mut u32 as *mut _,
            std::mem::size_of_val(&http2) as u32,
        );
        let mut extra = String::from("Accept-Encoding: identity\r\n");
        if let Some(range) = range {
            extra.push_str(&format!("Range: {range}\r\n"));
            let validator = super::range_validator(job);
            if !validator.is_empty() {
                extra.push_str(&format!("If-Range: {validator}\r\n"));
            }
        }
        for (key, value) in &job.headers {
            if !super::header_allowed_on_request(key, value) {
                continue;
            }
            extra.push_str(&format!("{key}: {value}\r\n"));
        }
        if WinHttpAddRequestHeaders(
            request,
            wide(&extra).as_ptr(),
            extra.encode_utf16().count() as u32,
            WINHTTP_ADDREQ_FLAG_ADD,
        ) == 0
        {
            return Err(EngineError::Failed(format!(
                "WinHttpAddRequestHeaders {}",
                GetLastError()
            )));
        }
        let request_body_ptr = if request_body.is_empty() {
            null_mut()
        } else {
            request_body.as_mut_ptr() as *mut _
        };
        if WinHttpSendRequest(
            request,
            null_mut(),
            0,
            request_body_ptr,
            request_body_len,
            request_body_len,
            context,
        ) == 0
        {
            let err = GetLastError();
            return Err(EngineError::Failed(format!("WinHttpSendRequest {err}")));
        }
        body.wait("WinHttpSendRequest")?;
        if WinHttpReceiveResponse(request, null_mut()) == 0 {
            let err = GetLastError();
            return Err(EngineError::Failed(format!("WinHttpReceiveResponse {err}")));
        }
        body.wait("WinHttpReceiveResponse")?;
        let mut status: u32 = 0;
        let mut status_size = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null_mut(),
            &mut status as *mut u32 as *mut _,
            &mut status_size,
            null_mut(),
        ) == 0
        {
            let err = GetLastError();
            return Err(EngineError::Failed(format!("WinHttpQueryHeaders {err}")));
        }
        let raw_headers = query_header_string(request, WINHTTP_QUERY_RAW_HEADERS_CRLF)
            .ok_or_else(|| EngineError::Failed("missing WinHTTP response headers".into()))?;
        let meta = super::parse_header_meta(&raw_headers)?;
        super::record_download_type(job, status as u16, &raw_headers);
        let accept_ranges = meta.accept_ranges || meta.content_range.is_some();
        body.recycle_connect = true;
        Ok(super::FetchResult {
            final_url: url.to_string(),
            status: status as u16,
            location: meta.location,
            content_range: meta.content_range,
            content_length: meta.content_length,
            content_type: meta.content_type,
            content_encoding: meta.content_encoding,
            retry_after: meta.retry_after,
            etag: meta.etag,
            last_modified: meta.last_modified,
            accept_ranges,
            body: Body::WinHttp(body),
        })
    }
}

fn query_header_string(request: *mut core::ffi::c_void, query: u32) -> Option<String> {
    // SAFETY: `request` is a live WinHTTP request handle after `HEADERS_AVAILABLE`.
    // The first `WinHttpQueryHeaders` queries the required byte size (`lpBuffer` null),
    // and the second writes at most `actual` bytes into `buf` (`Vec<u16>`).
    unsafe {
        let mut size: u32 = 0;
        WinHttpQueryHeaders(
            request,
            query,
            null_mut(),
            null_mut(),
            &mut size,
            null_mut(),
        );
        if size == 0 || size > 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2).saturating_add(1)];
        let mut actual = (buf.len() * 2) as u32;
        if WinHttpQueryHeaders(
            request,
            query,
            null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut actual,
            null_mut(),
        ) == 0
        {
            return None;
        }
        let max_units = ((actual as usize) / 2).min(buf.len());
        let end = buf[..max_units]
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(max_units);
        let text = String::from_utf16_lossy(&buf[..end]);
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}
