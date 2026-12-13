//! Range scheduler.

use super::*;

#[cfg(test)]
pub(super) fn active_split_minimum(job: &Job, setting: Option<&str>) -> Option<u64> {
    active_split_minimum_for_session(job, false, setting)
}

pub(super) fn active_split_minimum_for_session(
    job: &Job,
    session_accept_ranges: bool,
    setting: Option<&str>,
) -> Option<u64> {
    let enabled = !matches!(
        setting.map(str::trim),
        Some("0" | "false" | "FALSE" | "off" | "OFF")
    );
    let validator_safe = (job.etag.trim().is_empty() || header_token_ok(job.etag.trim()))
        && (job.last_modified.trim().is_empty() || header_token_ok(job.last_modified.trim()));
    let can_split = !range_validator(job).is_empty()
        || (session_accept_ranges && job.total > 0 && validator_safe);
    (enabled && can_split).then_some(256 * 1024)
}

pub(super) fn range_chunk_size(total: u64, workers: usize, requested: u64) -> u64 {
    let balanced = total.div_ceil((workers * 4) as u64).max(256 * 1024);
    // Limit the initial work list even when the advertised length is enormous.
    requested
        .max(64 * 1024)
        .min(balanced)
        .max(total.div_ceil(65_536))
}

#[derive(Clone, Debug)]
pub(super) enum EngineErrorCode {
    Pause,
    Cancel,
    RangeUnsupported(String),
    /// 服务器对 Range 请求直接返回 200 整包，且本次下载没有已保留片段、响应身份与任务一致。
    /// 这与 If-Range 未命中（身份已变）或续传位置错位有本质区别：这里只是服务器不支持 Range，
    /// 整包 body 就是目标资源，可以退回单流下载。
    RangeIgnored(String),
    Failed(String),
}

impl EngineErrorCode {
    pub(super) fn into_error(self) -> EngineError {
        match self {
            Self::Pause => EngineError::Pause,
            Self::Cancel => EngineError::Cancel,
            Self::RangeUnsupported(message) => EngineError::RangeUnsupported(message),
            // 对外语义不变：仍然是 RANGE_UNSUPPORTED 退出码与同一条消息，
            // 只有 download_ranges 会识别这个变体并决定退回单流。
            Self::RangeIgnored(message) => EngineError::RangeUnsupported(message),
            Self::Failed(message) => EngineError::Failed(message),
        }
    }
}

pub(super) fn check_range_control(job: &Job, stop: &AtomicBool) -> Result<(), EngineErrorCode> {
    // 进度线程也会因暂停设置 stop；必须先保留控制文件中的暂停原因。
    check_job_control(job).map_err(|error| match error {
        EngineError::Pause => EngineErrorCode::Pause,
        EngineError::Cancel => EngineErrorCode::Cancel,
        other => EngineErrorCode::Failed(other.to_string()),
    })?;
    if stop.load(Ordering::SeqCst) {
        return Err(EngineErrorCode::Cancel);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct WorkRange {
    pub(super) start: u64,
    pub(super) end: u64,
}

// 先让已发出的请求传输一段时间，避免空闲连接立即重复请求正常响应的尾部。
const TAIL_SPLIT_DELAY: Duration = Duration::from_secs(1);

pub(super) struct ActiveProgress {
    pub(super) cursor: u64,
    pub(super) stop: u64,
    // Exclusive end of bytes reserved by the reader, including a pending write.
    pub(super) reserved_until: u64,
    // 响应校验通过或上次分流后的采样时间与起始偏移。等待限速时不采样。
    pub(super) split_sample: Option<(Instant, u64)>,
}

impl ActiveProgress {
    // 调用前旧响应必须已销毁或不再写入；新响应通过校验后才能重新开放分流。
    pub(super) fn begin_fetch(&mut self) -> (u64, u64) {
        self.split_sample = None;
        self.reserved_until = self.cursor;
        (self.cursor, self.stop)
    }

    pub(super) fn start_split_sample(&mut self) {
        self.split_sample = Some((Instant::now(), self.cursor));
    }

    fn available_tail(&self, now: Instant, minimum: u64) -> Option<u64> {
        let (since, start) = self.split_sample?;
        let elapsed = now.saturating_duration_since(since);
        if elapsed < TAIL_SPLIT_DELAY {
            return None;
        }
        let remaining = self
            .stop
            .saturating_add(1)
            .saturating_sub(self.reserved_until.max(self.cursor));
        // 按原连接的平均速度，拆出的半段至少还要传一秒才值得另发请求。
        let moved = self.cursor.saturating_sub(start);
        let half = remaining / 2;
        (half >= minimum
            && half as u128 * elapsed.as_millis()
                >= u128::from(moved) * TAIL_SPLIT_DELAY.as_millis())
        .then_some(remaining)
    }
}

pub(super) struct ActiveRange {
    pub(super) id: u64,
    pub(super) progress: Arc<Mutex<ActiveProgress>>,
}

pub(super) struct AdaptiveConnectionController {
    pub(super) maximum: usize,
    pub(super) desired: AtomicUsize,
    pub(super) successful_ranges: AtomicUsize,
}

impl AdaptiveConnectionController {
    pub(super) fn new(maximum: usize) -> Self {
        let maximum = maximum.max(1);
        Self {
            maximum,
            desired: AtomicUsize::new(maximum.min(ADAPTIVE_INITIAL_CONNECTIONS)),
            successful_ranges: AtomicUsize::new(0),
        }
    }

    pub(super) fn desired(&self) -> usize {
        self.desired.load(Ordering::Acquire)
    }

    pub(super) fn permits(&self, worker_index: usize) -> bool {
        worker_index < self.desired()
    }

    pub(super) fn note_success(&self) -> bool {
        let desired = self.desired();
        if desired >= self.maximum {
            return false;
        }
        let successes = self.successful_ranges.fetch_add(1, Ordering::AcqRel) + 1;
        if successes < ADAPTIVE_RAMP_SUCCESSES {
            return false;
        }
        let next = desired.saturating_add(ADAPTIVE_RAMP_STEP).min(self.maximum);
        if self
            .desired
            .compare_exchange(desired, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.successful_ranges.store(0, Ordering::Release);
            return true;
        }
        false
    }

    pub(super) fn note_congestion(&self) {
        let mut current = self.desired();
        loop {
            let reduced = current.div_ceil(2).max(1);
            match self.desired.compare_exchange(
                current,
                reduced,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        self.successful_ranges.store(0, Ordering::Release);
    }
}

pub(super) struct RangeScheduler {
    pub(super) pending: Mutex<Vec<WorkRange>>,
    pub(super) active: Mutex<Vec<ActiveRange>>,
    pub(super) next_id: AtomicU64,
    pub(super) playback_priority: AtomicU64,
    pub(super) connections: AdaptiveConnectionController,
    pub(super) wake_lock: Mutex<()>,
    pub(super) wake: Condvar,
    pub(super) split_minimum: Option<u64>,
    pub(super) retry_not_before: Mutex<Option<Instant>>,
}

impl RangeScheduler {
    pub(super) fn new(mut pending: Vec<WorkRange>, maximum_connections: usize) -> Self {
        // 普通领取从队尾取最长、起点最早的一段，避免每个请求都扫描整个队列。
        pending.sort_unstable_by_key(|item| {
            (
                item.end.saturating_sub(item.start),
                std::cmp::Reverse(item.start),
            )
        });
        Self {
            pending: Mutex::new(pending),
            active: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            playback_priority: AtomicU64::new(u64::MAX),
            connections: AdaptiveConnectionController::new(maximum_connections),
            wake_lock: Mutex::new(()),
            wake: Condvar::new(),
            split_minimum: None,
            retry_not_before: Mutex::new(None),
        }
    }

    pub(super) fn defer_requests(&self, delay: Duration) {
        let Some(until) = Instant::now().checked_add(delay) else {
            return;
        };
        let mut deadline = self
            .retry_not_before
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *deadline = Some(deadline.map_or(until, |previous| previous.max(until)));
    }

    pub(super) fn wait_for_request(
        &self,
        job: &Job,
        stop: &AtomicBool,
    ) -> Result<(), EngineErrorCode> {
        loop {
            check_range_control(job, stop)?;
            let remaining = self
                .retry_not_before
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .and_then(|until| until.checked_duration_since(Instant::now()));
            let Some(remaining) = remaining else {
                return Ok(());
            };
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    pub(super) fn claim(&self, worker_index: usize) -> Option<ActiveRange> {
        if !self.connections.permits(worker_index) {
            return None;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        if !self.connections.permits(worker_index) {
            return None;
        }
        let priority = self.playback_priority.swap(u64::MAX, Ordering::Relaxed);
        let priority_index = if priority == u64::MAX {
            None
        } else {
            pending
                .iter()
                .position(|item| item.start <= priority && priority <= item.end)
        };
        let mut active_ranges = self.active.lock().unwrap_or_else(|err| err.into_inner());
        let mut range = match priority_index {
            Some(index) => pending.remove(index),
            None => match pending.pop() {
                Some(range) => range,
                None => {
                    let minimum = self.split_minimum?;
                    let now = Instant::now();
                    let candidate = active_ranges
                        .iter()
                        .filter_map(|item| {
                            let p = item.progress.lock().unwrap_or_else(|err| err.into_inner());
                            Some((p.available_tail(now, minimum)?, item))
                        })
                        .max_by_key(|(remaining, _)| *remaining)
                        .map(|(_, item)| item)?;
                    let mut p = candidate
                        .progress
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    let remaining = p.available_tail(now, minimum)?;
                    let split = p.reserved_until.max(p.cursor) + remaining / 2;
                    let range = WorkRange {
                        start: split,
                        end: p.stop,
                    };
                    p.stop = split - 1;
                    p.start_split_sample();
                    range
                }
            },
        };
        if priority_index.is_some() && priority > range.start {
            let head = WorkRange {
                start: range.start,
                end: priority - 1,
            };
            let key = (head.end - head.start, std::cmp::Reverse(head.start));
            let index = pending.partition_point(|item| {
                (
                    item.end.saturating_sub(item.start),
                    std::cmp::Reverse(item.start),
                ) < key
            });
            pending.insert(index, head);
            range.start = priority;
        }
        let active = ActiveRange {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            progress: Arc::new(Mutex::new(ActiveProgress {
                cursor: range.start,
                stop: range.end,
                reserved_until: range.start,
                split_sample: None,
            })),
        };
        active_ranges.push(ActiveRange {
            id: active.id,
            progress: Arc::clone(&active.progress),
        });
        Some(active)
    }

    pub(super) fn note_success(&self) {
        if self.connections.note_success() {
            self.wake.notify_all();
        }
    }

    pub(super) fn note_congestion(&self) {
        self.connections.note_congestion();
    }

    pub(super) fn note_storage_latency(&self, elapsed: Duration) {
        // 只用 payload 写入阻塞判断背压；串行检查点的等锁与同步耗时不代表新增连接压力。
        if elapsed >= Duration::from_millis(250) {
            self.connections.note_congestion();
        }
    }

    pub(super) fn complete(&self, id: u64) {
        let pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        let mut active = self.active.lock().unwrap_or_else(|err| err.into_inner());
        active.retain(|item| item.id != id);
        let active_empty = active.is_empty();
        let pending_empty = pending.is_empty();
        drop(active);
        drop(pending);
        if (active_empty && pending_empty) || (self.split_minimum.is_some() && !active_empty) {
            self.wake.notify_all();
        }
    }

    pub(super) fn wait_for_change(&self) {
        let guard = self.wake_lock.lock().unwrap_or_else(|err| err.into_inner());
        let _ = self
            .wake
            .wait_timeout(guard, Duration::from_millis(100))
            .unwrap_or_else(|err| err.into_inner());
    }

    pub(super) fn is_idle(&self) -> bool {
        let pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        let active = self.active.lock().unwrap_or_else(|err| err.into_inner());
        pending.is_empty() && active.is_empty()
    }

    pub(super) fn active_ranges(&self) -> Vec<(u64, u64)> {
        self.active
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .filter_map(|item| {
                let progress = item.progress.lock().unwrap_or_else(|err| err.into_inner());
                (progress.cursor <= progress.stop)
                    .then_some((progress.cursor, progress.stop.saturating_add(1)))
            })
            .collect()
    }
}
