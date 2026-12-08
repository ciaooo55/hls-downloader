//! Checkpoints.

use super::*;

pub(super) fn completed_ranges_path(job: &Job) -> PathBuf {
    job.progress.with_file_name("native-engine.ranges.json")
}

pub(super) fn active_ranges_path(progress: &Path) -> PathBuf {
    progress.with_file_name("native-engine.active.json")
}

pub(super) fn write_active_ranges(progress: &Path, ranges: &[(u64, u64)]) {
    let path = active_ranges_path(progress);
    let payload = serde_json::json!({
        "ranges": ranges.iter().map(|(start, end)| serde_json::json!([start, end])).collect::<Vec<_>>(),
    });
    crate::task_control::publish_progress_file(&path, &payload.to_string(), false);
}

pub(super) fn remove_active_ranges(progress: &Path) {
    let path = active_ranges_path(progress);
    crate::task_control::forget_progress_file(&path);
    let _ = fs::remove_file(path);
}

pub(super) fn strong_etag(value: &str) -> String {
    let text = value.trim();
    if text.is_empty() || text.to_ascii_lowercase().starts_with("w/") {
        String::new()
    } else {
        text.to_string()
    }
}

/// Entity validators that identify the bytes a checkpoint describes.
#[derive(Clone, Copy)]
pub(crate) struct Validators<'a> {
    pub(crate) etag: &'a str,
    pub(crate) last_modified: &'a str,
}

impl Validators<'_> {
    fn is_empty(self) -> bool {
        strong_etag(self.etag).is_empty() && self.last_modified.trim().is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValidatorMatch {
    /// A validator both sides carry differs.
    Conflict,
    /// At least one validator both sides carry is equal, and none differs.
    Confirmed,
    /// No validator is carried by both sides.
    Unverified,
}

/// Compares every validator present on both sides (strong ETag, Last-Modified).
pub(crate) fn compare_validators(saved: Validators, current: Validators) -> ValidatorMatch {
    let pairs = [
        (strong_etag(saved.etag), strong_etag(current.etag)),
        (
            saved.last_modified.trim().to_string(),
            current.last_modified.trim().to_string(),
        ),
    ];
    let mut confirmed = false;
    for (left, right) in pairs {
        if left.is_empty() || right.is_empty() {
            continue;
        }
        if left != right {
            return ValidatorMatch::Conflict;
        }
        confirmed = true;
    }
    if confirmed {
        ValidatorMatch::Confirmed
    } else {
        ValidatorMatch::Unverified
    }
}

/// The single rule for reusing bytes written earlier: a shared validator must
/// confirm the entity. Without any validator on either side, only bytes written
/// by this same process session may be reused.
pub(crate) fn resume_identity_accepts(
    saved: Validators,
    saved_session: &str,
    current: Validators,
) -> bool {
    match compare_validators(saved, current) {
        ValidatorMatch::Conflict => false,
        ValidatorMatch::Confirmed => true,
        ValidatorMatch::Unverified => {
            saved.is_empty()
                && current.is_empty()
                && !saved_session.is_empty()
                && saved_session == process_session()
        }
    }
}

/// Identifies this engine process; written into checkpoints that carry no validator.
pub(crate) fn process_session() -> &'static str {
    static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SESSION.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        format!("{:x}-{nanos:x}", std::process::id())
    })
}

pub(crate) fn canonical_url_key(url: &str) -> String {
    hls_client::canonical_resource_key(url)
}

/// Resume only when the checkpoint belongs to the current resource and size.
pub(super) fn checkpoint_matches(job: &Job, value: &serde_json::Value) -> bool {
    if value.get("version").and_then(serde_json::Value::as_u64) != Some(2) {
        return false;
    }
    let Some(total) = value.get("total").and_then(serde_json::Value::as_u64) else {
        return false;
    };
    if total == 0 || total != job.total {
        return false;
    }
    let fallback_key;
    let expected_key = if job.resource_key.trim().is_empty() {
        fallback_key = canonical_url_key(&job.url);
        fallback_key.trim()
    } else {
        job.resource_key.trim()
    };
    let saved_key = value
        .get("resource_key")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    if expected_key.is_empty() || saved_key.is_empty() || saved_key != expected_key {
        return false;
    }
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    resume_identity_accepts(
        Validators {
            etag: text("etag"),
            last_modified: text("last_modified"),
        },
        text("session"),
        Validators {
            etag: &job.etag,
            last_modified: &job.last_modified,
        },
    )
}

pub(super) fn range_covered(completed: &[(u64, u64)], start: u64, end: u64) -> bool {
    completed
        .iter()
        .any(|(done_start, done_end)| *done_start <= start && *done_end >= end)
}

pub(super) fn normalize_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|(start, end)| end >= start);
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some((_, previous_end)) = merged.last_mut() {
            if start <= previous_end.saturating_add(1) {
                *previous_end = (*previous_end).max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

pub(super) fn covered_bytes(ranges: &[(u64, u64)]) -> u64 {
    ranges
        .iter()
        .map(|(start, end)| end.saturating_sub(*start).saturating_add(1))
        .sum()
}

pub(super) fn subtract_ranges(
    base_start: u64,
    base_end: u64,
    completed: &[(u64, u64)],
) -> Vec<WorkRange> {
    let mut cursor = base_start;
    let mut uncovered = Vec::new();
    for (done_start, done_end) in completed {
        if *done_end < cursor {
            continue;
        }
        if *done_start > base_end {
            break;
        }
        if *done_start > cursor {
            uncovered.push(WorkRange {
                start: cursor,
                end: done_start.saturating_sub(1).min(base_end),
            });
        }
        cursor = cursor.max(done_end.saturating_add(1));
        if cursor > base_end {
            break;
        }
    }
    if cursor <= base_end {
        uncovered.push(WorkRange {
            start: cursor,
            end: base_end,
        });
    }
    uncovered
}

pub(super) fn load_completed_ranges(job: &Job) -> Option<Vec<(u64, u64)>> {
    let text = fs::read_to_string(completed_ranges_path(job)).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    completed_ranges_from_checkpoint(job, &value)
}

/// Restore local progress after a crash. This does not authorize HTTP reuse:
/// run_job still probes the server and checks its current resource identity.
pub(crate) fn checkpoint_progress(job: &Job) -> Option<(u64, u64)> {
    let text = fs::read_to_string(completed_ranges_path(job)).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    let mut saved = job.clone();
    if saved.total == 0 {
        saved.total = value.get("total")?.as_u64()?;
    }
    if saved.etag.trim().is_empty() && saved.last_modified.trim().is_empty() {
        saved.etag = value
            .get("etag")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .into();
        saved.last_modified = value
            .get("last_modified")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .into();
    }
    let ranges = completed_ranges_from_checkpoint(&saved, &value)?;
    Some((covered_bytes(&ranges), saved.total))
}

pub(super) fn completed_ranges_from_checkpoint(
    job: &Job,
    value: &serde_json::Value,
) -> Option<Vec<(u64, u64)>> {
    if !checkpoint_matches(job, value) {
        return None;
    }
    // 必须在 set_len 预分配之前校验；补长后的零字节不能充当已下载数据。
    let output_len = fs::metadata(&job.output).ok()?.len();
    let items = value.get("ranges").and_then(|item| item.as_array())?;
    let ranges: Vec<(u64, u64)> = items
        .iter()
        .filter_map(|item| {
            let pair = item.as_array()?;
            Some((pair.first()?.as_u64()?, pair.get(1)?.as_u64()?))
        })
        .filter(|(start, end)| end >= start)
        .collect();
    if job.total == 0
        || ranges
            .iter()
            .any(|(start, end)| *start >= job.total || *end >= job.total || *end >= output_len)
    {
        return None;
    }
    Some(normalize_ranges(ranges))
}

pub(super) fn save_completed_ranges(
    job: &Job,
    ranges: &[(u64, u64)],
) -> Result<(), EngineErrorCode> {
    let payload = serde_json::json!({
        "version": 2,
        "resource_key": job.resource_key,
        "etag": job.etag,
        "last_modified": job.last_modified,
        "session": process_session(),
        "total": job.total,
        "ranges": ranges.iter().map(|(start, end)| serde_json::json!([start, end])).collect::<Vec<_>>(),
    });
    let path = completed_ranges_path(job);
    let tmp = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .map_err(|err| EngineErrorCode::Failed(format!("checkpoint open failed: {err}")))?;
    let text = payload.to_string();
    file.write_all(text.as_bytes())
        .map_err(|err| EngineErrorCode::Failed(format!("checkpoint write failed: {err}")))?;
    file.flush()
        .map_err(|err| EngineErrorCode::Failed(format!("checkpoint flush failed: {err}")))?;
    file.sync_all()
        .map_err(|err| EngineErrorCode::Failed(format!("checkpoint sync failed: {err}")))?;
    drop(file);
    crate::atomic_replace::replace_file(&tmp, &path)
        .map_err(|err| EngineErrorCode::Failed(format!("checkpoint replace failed: {err}")))?;
    // 进程内读者（Core 进度绘制、边播边下）读内存副本，不再每次打开解析检查点文件。
    crate::range_cache::record_written(&path, &text);
    Ok(())
}

pub(super) struct RangeCheckpoints {
    pub(super) durable: Mutex<Vec<(u64, u64)>>,
    pub(super) pending: Mutex<Vec<(u64, u64)>>,
    // 最近一次真正同步并写出记录的时间，所有 worker 共用，用于限制提交频率。
    pub(super) last_commit: Mutex<Instant>,
}

impl RangeCheckpoints {
    pub(super) fn new(durable: Vec<(u64, u64)>) -> Self {
        Self {
            durable: Mutex::new(durable),
            pending: Mutex::new(Vec::new()),
            last_commit: Mutex::new(Instant::now()),
        }
    }

    pub(super) fn since_last_commit(&self) -> Duration {
        self.last_commit
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .elapsed()
    }

    pub(super) fn mark_committed(&self) {
        *self
            .last_commit
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Instant::now();
    }
}

/// 传输中的周期检查点是否应提交。`playback` 仅在字节门槛已满足、时间门槛未满足时才求值。
pub(super) fn durable_checkpoint_due(
    unsynced: u64,
    since_last_commit: Duration,
    playback: impl FnOnce() -> bool,
) -> bool {
    if unsynced < DURABLE_CHECKPOINT_BYTES {
        return false;
    }
    unsynced >= DURABLE_CHECKPOINT_MAX_BYTES
        || since_last_commit >= DURABLE_CHECKPOINT_INTERVAL
        || playback()
}

pub(super) const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";
