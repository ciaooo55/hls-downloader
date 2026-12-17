//! Ranges.

use super::*;

// A panicking worker can leave an active range behind. Peers waiting for scheduler
// idle must stop even if the coordinator is joining a different worker first.
struct StopOnWorkerPanic<'a>(&'a AtomicBool);

impl Drop for StopOnWorkerPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

pub(super) fn download_ranges(job: &Job, session_accept_ranges: bool) -> Result<(), EngineError> {
    remove_active_ranges(&job.progress);
    let total = job.total;
    if total == 0 {
        return download_sequential(job, None, false);
    }
    let workers = job.connections.clamp(1, 64);
    // 先领取待办范围，只有队列耗尽后才考虑协助仍在传输的分段。
    let chunk = range_chunk_size(total, workers, job.chunk_bytes);
    let mut ranges = Vec::new();
    let mut start = 0u64;
    while start < total {
        let end = start.saturating_add(chunk - 1).min(total - 1);
        ranges.push((start, end));
        start = end + 1;
    }
    let output_existed =
        job.output.exists() && job.output.metadata().map(|meta| meta.len()).unwrap_or(0) > 0;
    let loaded = if output_existed {
        match load_completed_ranges(job) {
            Some(ranges) => ranges,
            None => {
                let _ = crate::range_cache::remove(&completed_ranges_path(job));
                Vec::new()
            }
        }
    } else {
        let _ = crate::range_cache::remove(&completed_ranges_path(job));
        Vec::new()
    };
    let already = covered_bytes(&loaded);
    let pending: Vec<WorkRange> = ranges
        .iter()
        .flat_map(|(range_start, range_end)| {
            let first = loaded.partition_point(|(_, end)| end < range_start);
            subtract_ranges(*range_start, *range_end, &loaded[first..])
        })
        .collect();
    {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&job.output)
            .map_err(|err| EngineError::Failed(err.to_string()))?;
        mark_file_sparse(&file);
        file.set_len(total)
            .map_err(|err| EngineError::Failed(err.to_string()))?;
    }
    if pending.is_empty() {
        if !job
            .control
            .with_file_name("playback-byte-priority")
            .exists()
        {
            let _ = crate::range_cache::remove(&completed_ranges_path(job));
        }
        write_progress(&job.progress, total, total, 0.0, "done");
        return Ok(());
    }
    // 只有"从零开始"的下载才能把 200 解释成服务器不支持 Range：此时没有任何已保留片段，
    // 续传偏移也为 0，整包 body 可以安全地作为完整资源使用。
    // 失效检查点的残留文件不会复用，也属于从零开始；文件存在本身不代表有效断点。
    let fresh_start = loaded.is_empty() && job.resume_from == 0;
    let split_minimum = active_split_minimum_for_session(
        job,
        session_accept_ranges,
        std::env::var("HLS_HTTP_ACTIVE_SPLIT").ok().as_deref(),
    );
    let max_useful_workers = if let Some(minimum) = split_minimum {
        pending
            .iter()
            .map(|range| ((range.end - range.start + 1) / minimum).max(1) as usize)
            .sum::<usize>()
            .max(pending.len())
    } else {
        pending.len()
    };
    let workers = workers.min(max_useful_workers);
    let mut scheduler = RangeScheduler::new(pending, workers);
    scheduler.split_minimum = split_minimum;
    let scheduler = Arc::new(scheduler);
    let downloaded = Arc::new(AtomicU64::new(already));
    let completed = Arc::new(RangeCheckpoints::new(loaded));
    let failed = Arc::new(Mutex::new(None::<EngineErrorCode>));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for worker_index in 0..workers {
        let job = job.clone();
        let network_scope = media_network_scope();
        let network_policy = crate::net_policy::current_network_policy();
        let throttle = crate::net_policy::current_throttle_context();
        let scheduler = Arc::clone(&scheduler);
        let downloaded = Arc::clone(&downloaded);
        let completed = Arc::clone(&completed);
        let failed = Arc::clone(&failed);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _guard = StopOnWorkerPanic(&stop);
            let _network = set_media_network_scope(network_scope);
            crate::net_policy::with_network_policy(network_policy, || {
                crate::net_policy::with_throttle_context(throttle, || {
                    range_worker(
                        worker_index,
                        &job,
                        scheduler,
                        downloaded,
                        completed,
                        failed,
                        Arc::clone(&stop),
                        fresh_start,
                    )
                })
            })
        }));
    }
    let progress_stop = Arc::clone(&stop);
    let progress_downloaded = Arc::clone(&downloaded);
    let progress_path = job.progress.clone();
    let progress_control = job.control.clone();
    let progress_outer_stop = job.range_stop.clone();
    let progress_scheduler = Arc::clone(&scheduler);
    let mut rate = TransferRate::new(downloaded.load(Ordering::SeqCst));
    let progress = thread::spawn(move || {
        while !progress_stop.load(Ordering::SeqCst) {
            if progress_outer_stop
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst))
                || matches!(
                    read_control(&progress_control),
                    Control::Pause | Control::Cancel
                )
            {
                progress_stop.store(true, Ordering::SeqCst);
                break;
            }
            let bytes = progress_downloaded.load(Ordering::SeqCst);
            write_progress(
                &progress_path,
                bytes,
                total,
                rate.sample(bytes) as f64,
                "downloading",
            );
            write_active_ranges(&progress_path, &progress_scheduler.active_ranges());
            if let Some(root) = progress_control.parent() {
                // 播放路径写入时同时更新内存值；文件每任务至多每秒重读一次。
                if let Some(position) = crate::media::preview::byte_priority(root) {
                    progress_scheduler
                        .playback_priority
                        .store(position, Ordering::Relaxed);
                }
            }
            thread::sleep(Duration::from_millis(200));
        }
    });
    let mut fallback_response = None;
    let mut worker_panicked = false;
    for handle in handles {
        match handle.join() {
            Ok(Some(response)) => fallback_response = Some(response),
            Ok(None) => {}
            Err(_) => worker_panicked = true,
        }
    }
    stop.store(true, Ordering::SeqCst);
    let _ = progress.join();
    remove_active_ranges(&job.progress);
    if worker_panicked {
        return Err(EngineError::Failed("下载分段线程异常退出，请重试".into()));
    }
    if let Some(code) = failed.lock().unwrap_or_else(|err| err.into_inner()).take() {
        // 从零开始的下载遇到"服务器根本不支持 Range"时，退回单流整包下载：
        // 已启动的 worker 全部join 完毕，不会有并发写；download_sequential 会重建输出文件。
        // 这样用户至少能拿到文件（失去分段并发与断点续传），而不是拿着已到手的整包失败。
        if fresh_start && matches!(code, EngineErrorCode::RangeIgnored(_)) {
            check_job_control(job)?;
            let _ = crate::range_cache::remove(&completed_ranges_path(job));
            remove_active_ranges(&job.progress);
            return download_sequential(job, fallback_response, false);
        }
        return Err(code.into_error());
    }
    match read_control(&job.control) {
        Control::Pause => return Err(EngineError::Pause),
        Control::Cancel => return Err(EngineError::Cancel),
        Control::Run => {}
    }
    let got = downloaded.load(Ordering::SeqCst);
    if got != total {
        return Err(EngineError::Failed(format!("downloaded {got} of {total}")));
    }
    let final_len = fs::metadata(&job.output)
        .map(|meta| meta.len())
        .unwrap_or(0);
    if final_len != total {
        return Err(EngineError::Failed(format!(
            "file length mismatch, expected {total}, got {final_len}"
        )));
    }
    // 边播边下必须继续依据已落盘范围读取，直至 Core 切换成品后统一清理。
    if !job
        .control
        .with_file_name("playback-byte-priority")
        .exists()
    {
        let _ = crate::range_cache::remove(&completed_ranges_path(job));
    }
    write_progress(&job.progress, total, total, 0.0, "done");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn range_worker(
    worker_index: usize,
    job: &Job,
    scheduler: Arc<RangeScheduler>,
    downloaded: Arc<AtomicU64>,
    completed: Arc<RangeCheckpoints>,
    failed: Arc<Mutex<Option<EngineErrorCode>>>,
    stop: Arc<AtomicBool>,
    // 本次下载是否从零开始（无已保留片段、无续传偏移），含义见 fetch_range。
    fresh: bool,
) -> Option<FetchResult> {
    let outer_stop = job.range_stop.clone();
    let _outer_stop_scope = set_range_outer_stop(outer_stop.clone());
    let mut transport_job = job.clone();
    transport_job.range_stop = Some(Arc::clone(&stop));
    let job = &transport_job;
    // 每个 range worker 都是一条连接，各占一个全局 / 每主机连接预算名额，直到退出。
    let _connection = match crate::net_policy::acquire(&job.url, || {
        if outer_stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(EngineError::Cancel);
        }
        check_job_control(job)
    }) {
        Ok(connection) => connection,
        Err(error) => {
            let code = match error {
                EngineError::Pause => EngineErrorCode::Pause,
                EngineError::Cancel => EngineErrorCode::Cancel,
                other => EngineErrorCode::Failed(other.to_string()),
            };
            let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
            if slot.is_none() {
                *slot = Some(code);
            }
            stop.store(true, Ordering::SeqCst);
            return None;
        }
    };
    // 尚未领取范围的 worker 不打开文件或分配写缓冲；首次启用后复用同一个 writer。
    let mut writer: Option<BufWriter<File>> = None;
    loop {
        match read_control(&job.control) {
            Control::Pause => {
                let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
                if slot.is_none() {
                    *slot = Some(EngineErrorCode::Pause);
                }
                stop.store(true, Ordering::SeqCst);
                return None;
            }
            Control::Cancel => {
                let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
                if slot.is_none() {
                    *slot = Some(EngineErrorCode::Cancel);
                }
                stop.store(true, Ordering::SeqCst);
                return None;
            }
            Control::Run => {}
        }
        if outer_stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
            if slot.is_none() {
                *slot = Some(EngineErrorCode::Cancel);
            }
            stop.store(true, Ordering::SeqCst);
            return None;
        }
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        let Some(active) = scheduler.claim(worker_index) else {
            if scheduler.is_idle() {
                return None;
            }
            scheduler.wait_for_change();
            continue;
        };
        let file = match &mut writer {
            Some(file) => file,
            slot @ None => {
                let Ok(file) = OpenOptions::new().read(true).write(true).open(&job.output) else {
                    let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
                    if slot.is_none() {
                        *slot = Some(EngineErrorCode::Failed("open payload failed".into()));
                    }
                    stop.store(true, Ordering::SeqCst);
                    scheduler.complete(active.id);
                    return None;
                };
                slot.insert(BufWriter::with_capacity(FILE_WRITE_BUFFER, file))
            }
        };
        let result = fetch_range(
            job,
            file,
            &active.progress,
            &downloaded,
            &completed,
            &scheduler,
            &stop,
            fresh,
        );
        match result {
            Ok(None) => {
                scheduler.complete(active.id);
            }
            Ok(Some(response)) => {
                let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
                // Only the first terminal result owns the response. Other
                // workers release theirs before the caller rebuilds the file.
                if slot.is_none() {
                    *slot = Some(EngineErrorCode::RangeIgnored(
                        "server ignored Range and returned 200".into(),
                    ));
                    stop.store(true, Ordering::SeqCst);
                    drop(slot);
                    scheduler.complete(active.id);
                    return Some(response);
                }
                drop(slot);
                scheduler.complete(active.id);
                return None;
            }
            Err(error) => {
                let mut slot = failed.lock().unwrap_or_else(|err| err.into_inner());
                if slot.is_none() {
                    *slot = Some(error);
                }
                stop.store(true, Ordering::SeqCst);
                drop(slot);
                scheduler.complete(active.id);
                return None;
            }
        }
    }
}

pub(super) fn persist_range_progress(
    job: &Job,
    file: &mut BufWriter<File>,
    completed: &RangeCheckpoints,
    start: u64,
    cursor: u64,
) -> Result<Duration, EngineErrorCode> {
    if cursor <= start {
        return Ok(Duration::ZERO);
    }
    let started = Instant::now();
    file.flush()
        .map_err(|err| EngineErrorCode::Failed(err.to_string()))?;
    let flushed = started.elapsed();
    completed
        .pending
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .push((start, cursor - 1));
    // 各 worker 必须先 flush 再登记。合并同时到达的检查点，所有调用方仍等落盘及续传记录成功。
    if !cfg!(test) {
        thread::sleep(Duration::from_millis(2));
    }
    let mut durable = completed
        .durable
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let locked = started.elapsed();
    if range_covered(&durable, start, cursor - 1) {
        completed
            .pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .retain(|(start, end)| !range_covered(&durable, *start, *end));
        return Ok(flushed);
    }
    let pending = normalize_ranges(std::mem::take(
        &mut *completed
            .pending
            .lock()
            .unwrap_or_else(|err| err.into_inner()),
    ));
    if !range_covered(&pending, start, cursor - 1) {
        return Err(EngineErrorCode::Failed(
            "range checkpoint did not commit".into(),
        ));
    }
    file.get_ref()
        .sync_data()
        .map_err(|err| EngineErrorCode::Failed(err.to_string()))?;
    let synced = started.elapsed();
    let next = normalize_ranges(durable.iter().copied().chain(pending).collect());
    save_completed_ranges(job, &next)?;
    *durable = next;
    completed.mark_committed();
    let elapsed = started.elapsed();
    if std::env::var_os("HLS_HTTP_IO_PROFILE").is_some() {
        eprintln!(
            "http_checkpoint_us={} flush_us={} lock_us={} sync_us={} metadata_us={}",
            elapsed.as_micros(),
            flushed.as_micros(),
            locked.saturating_sub(flushed).as_micros(),
            synced.saturating_sub(locked).as_micros(),
            elapsed.saturating_sub(synced).as_micros(),
        );
    }
    Ok(flushed)
}

pub(super) fn wait_before_range_retry(
    job: &Job,
    stop: &AtomicBool,
    failed_attempts: u32,
) -> Result<(), EngineErrorCode> {
    if failed_attempts >= MAX_RANGE_ATTEMPTS {
        return Ok(());
    }
    let delay_ms = if cfg!(test) {
        1
    } else {
        range_retry_delay_ms(failed_attempts, retry_jitter_seed())
    };
    let mut waited = 0u64;
    while waited < delay_ms {
        check_range_control(job, stop)?;
        let step = (delay_ms - waited).min(50);
        thread::sleep(Duration::from_millis(step));
        waited += step;
    }
    Ok(())
}

/// 指数退避加抖动：基准 200/400/800/1600 ms，实际取 [基准, 1.5×基准]。
/// 同一任务多个连接常因同一次网络抖动一起失败，固定间隔会让它们同步重连、再次同时触发限流。
pub(super) fn range_retry_delay_ms(failed_attempts: u32, seed: u64) -> u64 {
    let base = 200u64.saturating_mul(1u64 << failed_attempts.saturating_sub(1).min(3));
    let spread = base / 2;
    base + seed % (spread + 1)
}

pub(super) fn retry_jitter_seed() -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    // RandomState 每次构造带不同密钥；再混入线程与时间，不需要额外依赖。
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    thread::current().id().hash(&mut hasher);
    Instant::now().hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn extract_http_status(error: &str) -> Option<u16> {
    let upper = error.to_ascii_uppercase();
    for marker in ["HTTP ", "HTTP_", "STATUS ", "STATUS="] {
        let mut start = 0;
        while let Some(offset) = upper[start..].find(marker) {
            let value_start = start + offset + marker.len();
            let digits: String = upper[value_start..]
                .chars()
                .take_while(char::is_ascii_digit)
                .take(3)
                .collect();
            if let Ok(status) = digits.parse::<u16>() {
                if (100..=599).contains(&status) {
                    return Some(status);
                }
            }
            start = value_start;
        }
    }
    None
}

pub(crate) fn retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

// Same shared range state as range_worker; bundling it would only move the arguments.
#[allow(clippy::too_many_arguments)]
pub(super) fn fetch_range(
    job: &Job,
    file: &mut BufWriter<File>,
    progress: &Arc<Mutex<ActiveProgress>>,
    downloaded: &AtomicU64,
    completed: &RangeCheckpoints,
    scheduler: &RangeScheduler,
    stop: &AtomicBool,
    // 本次下载是否从零开始（没有已保留片段、没有续传偏移）。只有为真时，
    // 服务器返回 200 才能被解释为"不支持 Range"而不是"资源身份已变"。
    fresh: bool,
) -> Result<Option<FetchResult>, EngineErrorCode> {
    let start = progress
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .cursor;
    let mut durable_cursor = start;
    let mut failed_attempts = 0u32;
    loop {
        scheduler.wait_for_request(job, stop)?;
        let (mut cursor, target_end) = progress
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .begin_fetch();
        if cursor > target_end {
            return Ok(None);
        }
        let request_start = cursor;
        let range = format!("bytes={cursor}-{target_end}");
        let mut fetched = match fetch(job, Some(&range)) {
            Ok(result) => result,
            Err(EngineError::RangeUnsupported(message)) => {
                return Err(EngineErrorCode::RangeUnsupported(message));
            }
            Err(EngineError::Pause) => return Err(EngineErrorCode::Pause),
            Err(EngineError::Cancel) => return Err(EngineErrorCode::Cancel),
            Err(err) => {
                scheduler.note_congestion();
                failed_attempts += 1;
                if failed_attempts >= MAX_RANGE_ATTEMPTS {
                    return Err(EngineErrorCode::Failed(format!(
                        "range {request_start}-{target_end} failed after {failed_attempts} attempts: {err}"
                    )));
                }
                wait_before_range_retry(job, stop, failed_attempts)?;
                continue;
            }
        };
        if fetched.content_encoding && (fetched.status == 200 || fetched.status == 206) {
            return Err(EngineErrorCode::RangeUnsupported(
                "server returned Content-Encoding on byte range".into(),
            ));
        }
        if fetched.status == 200 {
            // 服务器忽略 Range 返回整包。只有当这次下载本来没有任何已保留片段、
            // 且响应身份与任务一致（或无身份可校验）时，才能断定"这只是不支持 Range 的服务器"，
            // 整包 body 就是目标资源；否则可能是 If-Range 未命中（资源已变）或续传位置错位，
            // 拼接整包会污染已保留数据，必须按原来的 RangeUnsupported 失败。
            let identity_matches =
                fetched.etag.is_empty() || job.etag.is_empty() || fetched.etag == job.etag;
            if fresh && identity_matches && require_response_identity(job, &fetched).is_ok() {
                // 200 正文转交单流后不再属于范围 worker；仍保留用户暂停/取消检查。
                fetched.body.detach_range_stop();
                return Ok(Some(fetched));
            }
            return Err(EngineErrorCode::RangeUnsupported(
                "server ignored Range and returned 200".into(),
            ));
        }
        if fetched.status != 206 {
            if retryable_http_status(fetched.status) {
                scheduler.note_congestion();
                if let Some(delay) = fetched.retry_after {
                    if delay > MAX_RANGE_RETRY_AFTER {
                        return Err(EngineErrorCode::Failed(format!(
                            "HTTP {}: Retry-After {}s exceeds automatic retry window",
                            fetched.status,
                            delay.as_secs()
                        )));
                    }
                    scheduler.defer_requests(delay);
                }
                failed_attempts += 1;
                if failed_attempts >= MAX_RANGE_ATTEMPTS {
                    return Err(EngineErrorCode::Failed(format!(
                        "HTTP {} after {failed_attempts} attempts",
                        fetched.status
                    )));
                }
                drop(fetched);
                wait_before_range_retry(job, stop, failed_attempts)?;
                continue;
            }
            return Err(EngineErrorCode::Failed(format!("HTTP {}", fetched.status)));
        }
        if let Err(error) = require_response_identity(job, &fetched) {
            return Err(EngineErrorCode::RangeUnsupported(error.to_string()));
        }
        if let Err(err) = require_content_range_start(fetched.content_range.as_deref(), cursor) {
            return Err(match err {
                EngineError::RangeUnsupported(message) => {
                    EngineErrorCode::RangeUnsupported(message)
                }
                other => EngineErrorCode::Failed(other.to_string()),
            });
        }
        if let Err(err) = require_content_range_total(fetched.content_range.as_deref(), job.total) {
            return Err(match err {
                EngineError::RangeUnsupported(message) => {
                    EngineErrorCode::RangeUnsupported(message)
                }
                other => EngineErrorCode::Failed(other.to_string()),
            });
        }
        // A capped response is valid, but its declared span must bound every
        // byte written. Content-Length describes that span, not the whole job.
        let response_end = parse_content_range(fetched.content_range.as_deref().unwrap_or(""))
            .expect("validated Content-Range")
            .1;
        if response_end > target_end
            || fetched
                .content_length
                .is_some_and(|length| length != response_end - cursor + 1)
        {
            return Err(EngineErrorCode::RangeUnsupported(
                "Content-Range response length mismatch".into(),
            ));
        }
        if scheduler.split_minimum.is_some() {
            progress
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .start_split_sample();
        }
        let mut reader = fetched.body;
        if file.seek(SeekFrom::Start(cursor)).is_err() {
            return Err(EngineErrorCode::Failed("seek failed".into()));
        }
        let mut buffer = vec![0u8; WRITE_BATCH];
        let mut read_error = None;
        let mut ramp_counted = false;
        let mut last_control = Instant::now() - Duration::from_millis(50);
        loop {
            // 网络 read 的实际块往往远小于 WRITE_BATCH，不能每次 read 都重新打开控制文件。
            if stop.load(Ordering::SeqCst)
                || range_outer_stopped()
                || last_control.elapsed() >= Duration::from_millis(50)
            {
                last_control = Instant::now();
                if let Err(error) = check_range_control(job, stop) {
                    persist_range_progress(job, file, completed, start, cursor)?;
                    return Err(error);
                }
            }
            let read_limit = {
                let mut state = progress.lock().unwrap_or_else(|err| err.into_inner());
                let limit = state
                    .stop
                    .min(response_end)
                    .saturating_add(1)
                    .saturating_sub(cursor)
                    .min(buffer.len() as u64) as usize;
                state.reserved_until = cursor + limit as u64;
                limit
            };
            if read_limit == 0 {
                break;
            }
            let read = reader.read(&mut buffer[..read_limit]);
            // read 可能阻塞，返回后不能将协调器已停止的响应继续写盘。
            if stop.load(Ordering::SeqCst) || range_outer_stopped() {
                if let Err(error) = check_range_control(job, stop) {
                    persist_range_progress(job, file, completed, start, cursor)?;
                    return Err(error);
                }
            }
            let count = match read {
                Ok(count) => count,
                Err(err) => {
                    if let Err(control_err) = check_range_control(job, stop) {
                        if cursor > durable_cursor {
                            persist_range_progress(job, file, completed, start, cursor)?;
                        }
                        return Err(control_err);
                    }
                    if cursor > durable_cursor && failed_attempts + 1 >= MAX_RANGE_ATTEMPTS {
                        persist_range_progress(job, file, completed, start, cursor)?;
                        durable_cursor = cursor;
                    }
                    read_error = Some(err.to_string());
                    break;
                }
            };
            if count == 0 {
                break;
            }
            let current_stop = progress.lock().unwrap_or_else(|err| err.into_inner()).stop;
            let remain = current_stop.saturating_add(1).saturating_sub(cursor) as usize;
            let take = count.min(remain);
            if cursor + take as u64 == response_end + 1 && fetched.content_length.is_none() {
                // Validate the entity terminator before checkpointing its final bytes.
                match reader.read(&mut [0]) {
                    Ok(0) => {}
                    Ok(_) => {
                        if cursor > durable_cursor {
                            persist_range_progress(job, file, completed, start, cursor)?;
                        }
                        return Err(EngineErrorCode::RangeUnsupported(
                            "range body exceeds Content-Range".into(),
                        ));
                    }
                    Err(error) => {
                        if cursor > durable_cursor {
                            persist_range_progress(job, file, completed, start, cursor)?;
                        }
                        check_range_control(job, stop)?;
                        return Err(EngineErrorCode::Failed(error.to_string()));
                    }
                }
            }
            let mut waited_for_budget = false;
            if take > 0 {
                if let Err(error) = crate::net_policy::consume(take, || {
                    // 仅在限速或配额实际阻塞时暂停分流。其他连接也受同一预算约束。
                    if !waited_for_budget && scheduler.split_minimum.is_some() {
                        progress
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .split_sample = None;
                        waited_for_budget = true;
                    }
                    check_range_control(job, stop)
                }) {
                    persist_range_progress(job, file, completed, start, cursor)?;
                    return Err(error);
                }
                let write_started = Instant::now();
                if file.write_all(&buffer[..take]).is_err() {
                    return Err(EngineErrorCode::Failed("write failed".into()));
                }
                scheduler.note_storage_latency(write_started.elapsed());
            }
            cursor += take as u64;
            // 限速等待和磁盘写入不能占用进度锁，否则 active_ranges 会阻塞整个进度发布线程。
            {
                let mut state = progress.lock().unwrap_or_else(|err| err.into_inner());
                state.cursor = cursor;
                state.reserved_until = cursor;
                if waited_for_budget {
                    state.start_split_sample();
                }
            }
            downloaded.fetch_add(take as u64, Ordering::SeqCst);
            // 大分段不必全部写完才增加并发。每个已校验的 206 响应只计一次，
            // 后续短读、限流和磁盘背压仍走原有退让逻辑。
            if !ramp_counted && !waited_for_budget && cursor - request_start >= 512 * 1024 {
                scheduler.note_success();
                ramp_counted = true;
            }
            if durable_checkpoint_due(
                cursor.saturating_sub(durable_cursor),
                completed.since_last_commit(),
                || {
                    job.control
                        .parent()
                        .is_some_and(crate::media::preview::has_byte_priority)
                },
            ) {
                scheduler.note_storage_latency(persist_range_progress(
                    job, file, completed, start, cursor,
                )?);
                durable_cursor = cursor;
            }
            if cursor > current_stop.min(response_end) {
                break;
            }
        }
        // 重试前销毁旧响应，避免重新开放分流时仍有旧 reader 能继续写入。
        drop(reader);
        let current_stop = progress.lock().unwrap_or_else(|err| err.into_inner()).stop;
        if cursor > current_stop {
            if durable_cursor != cursor {
                scheduler.note_storage_latency(persist_range_progress(
                    job, file, completed, start, cursor,
                )?);
            }
            if !ramp_counted {
                scheduler.note_success();
            }
            return Ok(None);
        }
        persist_range_progress(job, file, completed, start, cursor)?;
        durable_cursor = cursor;
        if cursor > request_start {
            failed_attempts = 0;
            if read_error.is_some() || cursor <= response_end {
                scheduler.note_congestion();
            } else if !ramp_counted {
                scheduler.note_success();
            }
            if read_error.is_some() {
                wait_before_range_retry(job, stop, 1)?;
            }
            continue;
        }
        scheduler.note_congestion();
        failed_attempts += 1;
        if failed_attempts >= MAX_RANGE_ATTEMPTS {
            let detail = read_error.unwrap_or_else(|| "range response ended without data".into());
            return Err(EngineErrorCode::Failed(format!(
                "range {request_start}-{target_end} made no progress after {failed_attempts} attempts: {detail}"
            )));
        }
        wait_before_range_retry(job, stop, failed_attempts)?;
    }
}
