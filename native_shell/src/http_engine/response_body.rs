//! Response body.

use super::*;

pub(super) struct InterruptibleTcpStream {
    pub(super) stream: TcpStream,
    pub(super) control: PathBuf,
    pub(super) last_control: Instant,
    pub(super) range_stop: Option<Arc<AtomicBool>>,
    pub(super) outer_stop: Option<Arc<AtomicBool>>,
}

impl Read for InterruptibleTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        loop {
            if self.last_control.elapsed() >= Duration::from_millis(50) {
                self.last_control = Instant::now();
                match check_transfer_control_with_outer(
                    &self.control,
                    self.range_stop.as_deref(),
                    self.outer_stop.as_deref(),
                ) {
                    Ok(()) => {}
                    Err(_) => {
                        // Interrupted 会被 read_exact 自动重试，不能用它表达任务停止。
                        return Err(std::io::Error::other("HTTP transfer stopped"));
                    }
                }
            }
            match self.stream.read(buf) {
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) && started.elapsed() < Duration::from_secs(60) => {}
                result => return result,
            }
        }
    }
}

pub(super) enum Body {
    Tcp {
        prefix: Vec<u8>,
        at: usize,
        stream: InterruptibleTcpStream,
        remaining: Option<u64>,
    },
    Chunked(ChunkedReader<Box<Body>>),
    Curl(Box<CurlBody>),
    #[cfg(windows)]
    WinHttp(winhttp::WinHttpBody),
}

impl Body {
    pub(super) fn detach_range_stop(&mut self) {
        match self {
            Self::Tcp { stream, .. } => stream.range_stop = None,
            Self::Chunked(body) => body.reader.get_mut().detach_range_stop(),
            #[cfg(windows)]
            Self::WinHttp(body) => body.range_stop = None,
            Self::Curl(body) => body.job.range_stop = None,
        }
    }
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp {
                prefix,
                at,
                stream,
                remaining,
            } => {
                if let Some(0) = remaining {
                    return Ok(0);
                }
                if *at < prefix.len() {
                    let take = (prefix.len() - *at).min(buf.len());
                    let take = match remaining {
                        Some(left) => take.min(*left as usize),
                        None => take,
                    };
                    buf[..take].copy_from_slice(&prefix[*at..*at + take]);
                    *at += take;
                    if let Some(left) = remaining.as_mut() {
                        *left = left.saturating_sub(take as u64);
                    }
                    return Ok(take);
                }
                let want = match remaining {
                    Some(left) => buf.len().min(*left as usize),
                    None => buf.len(),
                };
                let count = stream.read(&mut buf[..want])?;
                if let Some(left) = remaining.as_mut() {
                    *left = left.saturating_sub(count as u64);
                }
                Ok(count)
            }
            Self::Curl(body) => body.read(buf),
            Self::Chunked(body) => body.read(buf),
            #[cfg(windows)]
            Self::WinHttp(body) => body.read(buf),
        }
    }
}

// 分块定界属于传输层，写盘和进度统计只能看到解码后的实体字节。
pub(super) struct ChunkedReader<R> {
    pub(super) reader: BufReader<R>,
    pub(super) remaining: u64,
    pub(super) need_crlf: bool,
    pub(super) finished: bool,
}

impl<R: Read> ChunkedReader<R> {
    pub(super) fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
            remaining: 0,
            need_crlf: false,
            finished: false,
        }
    }

    pub(super) fn line(&mut self) -> std::io::Result<Vec<u8>> {
        let mut line = Vec::new();
        // 大小行和 trailer 有界；不按服务端声明的分块大小分配内存。
        while line.len() < 8192 {
            let mut byte = [0];
            self.reader.read_exact(&mut byte)?;
            line.push(byte[0]);
            if byte[0] == b'\n' {
                if line.ends_with(b"\r\n") {
                    line.truncate(line.len() - 2);
                    return Ok(line);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunked line missing CRLF",
                ));
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "chunked line too long",
        ))
    }
}

impl<R: Read> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.finished {
            return Ok(0);
        }
        if self.remaining == 0 {
            if self.need_crlf {
                let mut crlf = [0; 2];
                self.reader.read_exact(&mut crlf)?;
                if crlf != *b"\r\n" {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "chunked data missing CRLF",
                    ));
                }
                self.need_crlf = false;
            }
            let line = self.line()?;
            let size = line.split(|byte| *byte == b';').next().unwrap_or_default();
            let size = std::str::from_utf8(size)
                .unwrap_or("")
                .trim_end_matches([' ', '\t']);
            if size.is_empty() || !size.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid chunked size",
                ));
            }
            self.remaining = u64::from_str_radix(size, 16).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "chunked size overflow")
            })?;
            if self.remaining == 0 {
                let mut trailer_bytes = 0;
                loop {
                    let line = self.line()?;
                    trailer_bytes += line.len() + 2;
                    if trailer_bytes > 64 * 1024 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "chunked trailers too long",
                        ));
                    }
                    if line.is_empty() {
                        break;
                    }
                    if !line.contains(&b':') {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid chunked trailer",
                        ));
                    }
                }
                self.finished = true;
                return Ok(0);
            }
            self.need_crlf = true;
        }
        let want = (buf.len() as u64).min(self.remaining) as usize;
        let count = self.reader.read(&mut buf[..want])?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "chunked body truncated",
            ));
        }
        self.remaining -= count as u64;
        Ok(count)
    }
}

/// One bounded reader lets the caller wait for data and observe task control.
/// Closing the receiver and killing curl also releases a blocked send/read;
/// Drop joins the reader, so redirects and abandoned tails leave no thread.
pub(super) struct CurlBody {
    pub(super) child: std::process::Child,
    pub(super) receiver: Option<std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>>,
    pub(super) reader: Option<thread::JoinHandle<()>>,
    pub(super) job: Job,
    pub(super) dir: PathBuf,
    pub(super) buffer: Vec<u8>,
    pub(super) at: usize,
    pub(super) received: u64,
    pub(super) limit: Option<u64>,
    pub(super) expected: Option<u64>,
    pub(super) last_control: Instant,
    pub(super) idle_since: Instant,
    pub(super) finished: bool,
    // 字段在 Drop::drop（结束子进程）之后才释放：名额覆盖整个进程生命周期。
    pub(super) _permit: crate::curl_slots::CurlPermit,
}

pub(super) const CURL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

impl CurlBody {
    pub(super) fn check_control(&mut self) -> std::io::Result<()> {
        if self.last_control.elapsed() >= Duration::from_millis(50) {
            self.last_control = Instant::now();
            check_job_control(&self.job)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            if fs::metadata(self.dir.join("headers")).is_ok_and(|meta| meta.len() > 64 * 1024) {
                return Err(std::io::Error::other(
                    "curl response headers exceed byte limit",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn next_buffer(&mut self) -> std::io::Result<bool> {
        self.next_buffer_with_timeout(CURL_IDLE_TIMEOUT)
    }

    pub(super) fn next_buffer_with_timeout(
        &mut self,
        idle_timeout: Duration,
    ) -> std::io::Result<bool> {
        // Measure socket/pipe read stall starting from this wait, never counting
        // caller-side rate-limiter or hourly-quota sleep between Read::read calls.
        self.idle_since = Instant::now();
        loop {
            self.check_control()?;
            let Some(receiver) = self.receiver.as_ref() else {
                return Ok(false);
            };
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => {
                    self.buffer = result?;
                    self.at = 0;
                    self.idle_since = Instant::now();
                    return Ok(true);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if self.idle_since.elapsed() >= idle_timeout {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "curl response stalled",
                        ));
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.idle_since = Instant::now();
                    loop {
                        self.check_control()?;
                        if let Some(status) = self.child.try_wait()? {
                            if !status.success() {
                                let error =
                                    fs::read_to_string(self.dir.join("stderr")).unwrap_or_default();
                                return Err(std::io::Error::other(format!(
                                    "curl-impersonate transfer failed ({status}): {}",
                                    error.trim()
                                )));
                            }
                            self.finished = true;
                            return Ok(false);
                        }
                        if self.idle_since.elapsed() >= idle_timeout {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "curl did not exit",
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    }
}

impl Read for CurlBody {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() || self.finished {
            return Ok(0);
        }
        self.check_control()?;
        if self.at == self.buffer.len() && !self.next_buffer()? {
            if self.expected.is_some_and(|length| length != self.received) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "curl response truncated",
                ));
            }
            return Ok(0);
        }
        let count = output.len().min(self.buffer.len() - self.at);
        let received = self.received + count as u64;
        if let Some(limit) = self.limit.filter(|&limit| received > limit) {
            return Err(std::io::Error::other(format!(
                "byte range response body exceeds {limit} bytes"
            )));
        }
        if self.expected.is_some_and(|length| received > length) {
            return Err(std::io::Error::other(
                "curl response exceeds expected length",
            ));
        }
        output[..count].copy_from_slice(&self.buffer[self.at..self.at + count]);
        self.at += count;
        self.received = received;
        // Callers may stop exactly at Content-Length/Content-Range. Validate
        // EOF and process success before releasing that final byte range.
        if self.expected == Some(received)
            && (self.at != self.buffer.len() || self.next_buffer()?)
        {
            return Err(std::io::Error::other(
                "curl response exceeds expected length",
            ));
        }
        Ok(count)
    }
}

impl Drop for CurlBody {
    fn drop(&mut self) {
        self.receiver.take();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(super) struct FetchResult {
    pub(super) final_url: String,
    pub(super) status: u16,
    pub(super) location: Option<String>,
    pub(super) content_range: Option<String>,
    pub(super) content_length: Option<u64>,
    pub(super) content_type: String,
    pub(super) content_encoding: bool,
    pub(super) retry_after: Option<Duration>,
    pub(super) etag: String,
    pub(super) last_modified: String,
    pub(super) accept_ranges: bool,
    pub(super) body: Body,
}

pub(super) struct MediaCancellation {
    pub(super) flag: Arc<AtomicBool>,
    pub(super) peer: Arc<TcpStream>,
    pub(super) last_check: Instant,
}

impl MediaCancellation {
    pub(super) fn stopped(&mut self) -> bool {
        if self.flag.load(Ordering::Relaxed) {
            return true;
        }
        if self.last_check.elapsed() < Duration::from_millis(100) {
            return false;
        }
        self.last_check = Instant::now();
        match self.peer.peek(&mut [0u8; 1]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => !matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    }
}

thread_local! {
    pub(super) static MEDIA_CANCELED: std::cell::RefCell<Option<MediaCancellation>> = const { std::cell::RefCell::new(None) };
}

pub(crate) struct MediaResponse {
    pub status: u16,
    pub final_url: String,
    pub content_type: String,
    pub content_length: Option<u64>,
    pub content_range: Option<String>,
    pub accept_ranges: bool,
    pub(super) body: Body,
}

impl Read for MediaResponse {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        check_control(Path::new("")).map_err(|e| std::io::Error::other(e.to_string()))?;
        self.body.read(bytes)
    }
}

/// Open a streaming GET/HEAD with scoped replay and the existing redirect/proxy policy.
/// `spec.url` selects the initial request identity; `request_url` may add validated
/// LL-HLS delivery directives without losing that identity's exact URL headers.
/// The callback consumes the response on this thread, where cancellation also interrupts I/O.
#[allow(clippy::too_many_arguments)]
pub(crate) fn with_media_response<R>(
    spec: &crate::TaskSpec,
    replay: &str,
    request_url: &str,
    method: &str,
    range: Option<&str>,
    canceled: &Arc<AtomicBool>,
    peer: Arc<TcpStream>,
    consume: impl FnOnce(MediaResponse) -> Result<R, String>,
) -> Result<R, String> {
    struct Restore(Option<MediaCancellation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MEDIA_CANCELED.with(|slot| slot.replace(self.0.take()));
        }
    }
    peer.set_read_timeout(Some(Duration::from_millis(1)))
        .map_err(|e| e.to_string())?;
    let cancellation = MediaCancellation {
        flag: Arc::clone(canceled),
        peer,
        last_check: Instant::now() - Duration::from_secs(1),
    };
    let _restore = Restore(MEDIA_CANCELED.with(|slot| slot.replace(Some(cancellation))));
    if !matches!(method, "GET" | "HEAD") {
        return Err("媒体代理仅支持 GET/HEAD".into());
    }
    let mut job = Job {
        url: spec.url.clone(),
        headers: spec.headers.clone().into_iter().collect(),
        output: PathBuf::new(),
        connections: 1,
        chunk_bytes: 64 * 1024,
        total: 0,
        sequential: true,
        resume_from: 0,
        proxy: spec.proxy.clone(),
        resource_key: String::new(),
        etag: String::new(),
        last_modified: String::new(),
        control: PathBuf::new(),
        progress: PathBuf::new(),
        method: method.into(),
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: replay.into(),
        curl_body_limit: None,
        range_stop: None,
        installer_download: false,
        origin_boundary: spec.origin_boundary.clone(),
    };
    apply_browser_profile(&mut job.headers);
    check_job_control(&job).map_err(|e| e.to_string())?;
    // curl 的文件型回退会先缓存整部媒体，不适合局域网流式播放。
    let response =
        fetch_follow_restricted(&job, range, None, Some(request_url)).map_err(|e| e.to_string())?;
    if response.content_encoding {
        return Err("媒体服务器未返回 identity 编码".into());
    }
    consume(MediaResponse {
        status: response.status,
        final_url: response.final_url,
        content_type: response.content_type,
        content_length: response.content_length,
        content_range: response.content_range,
        accept_ranges: response.accept_ranges,
        body: response.body,
    })
}
