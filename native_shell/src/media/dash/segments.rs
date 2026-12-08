//! Segments.

use super::*;

pub(super) fn download_one(
    url: &str,
    range: Option<ByteRange>,
    headers: &HashMap<String, String>,
    proxy: &str,
    output: &Path,
    control: &Path,
    retry: RetryPolicy,
) -> Result<PathBuf, SegmentError> {
    let saved = save_dash_segment_with_retry(
        url,
        headers,
        proxy,
        output,
        control,
        range.map(|r| (r.start, r.length)),
        true,
        retry,
    );
    let _ = fs::remove_file(output.with_extension("progress.json"));
    let _ = fs::remove_file(output.with_extension("response.json"));
    saved
}

pub(super) fn relative_posix(task_dir: &Path, dest: &Path) -> String {
    dest.strip_prefix(task_dir)
        .unwrap_or(dest)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn dash_file_identity(
    kind: &str,
    slot: &str,
    representation: &str,
    url: &str,
    range: Option<ByteRange>,
    mime: &str,
) -> String {
    let mut payload = serde_json::json!({
        "kind": kind,
        "mime": mime,
        "representation": representation,
        "slot": slot,
        "url": crate::media::identity::stable_media_url(url),
    });
    if let Some(range) = range {
        payload["range"] = serde_json::json!([range.start, range.length]);
    }
    crate::crypto_lite::sha256_hex(payload.to_string().as_bytes())
}

#[derive(Default)]
pub(super) struct LandedSegment {
    pub(super) path: PathBuf,
    pub(super) identity: String,
    pub(super) size: u64,
    pub(super) init: bool,
}

// A stalled network read cannot postpone the oldest landed segment's deadline.
// Closing the sender drains the final batch on completion, pause, cancel or error.
pub(super) fn commit_vod_segments(
    receiver: std::sync::mpsc::Receiver<LandedSegment>,
    task_dir: &Path,
    vod: &mut DashCheckpoint,
) -> Result<(), String> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut pending = crate::media::checkpoint::SegmentBatch::default();
    loop {
        let next = match pending.remaining() {
            Some(timeout) => receiver.recv_timeout(timeout),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let closed = matches!(next, Err(RecvTimeoutError::Disconnected));
        let batch = match next {
            Ok(segment) => {
                let size = segment.size;
                let init = segment.init;
                match pending.push(segment, size) {
                    Some(batch) => batch,
                    None if init => pending.take(),
                    None => continue,
                }
            }
            Err(_) => pending.take(),
        };
        if !batch.is_empty() {
            let paths = batch.iter().map(|s| s.path.clone()).collect::<Vec<_>>();
            crate::media::checkpoint::sync_segment_files(&paths)?;
            for segment in batch {
                vod.remember(
                    &relative_posix(task_dir, &segment.path),
                    &segment.identity,
                    segment.size,
                );
            }
            vod.save(task_dir)?;
        }
        if closed {
            return Ok(());
        }
    }
}

pub(super) struct DashCheckpoint {
    pub(super) records: HashMap<String, (String, u64)>,
}

impl DashCheckpoint {
    pub(super) fn load(task_dir: &Path) -> Self {
        let Ok(text) = fs::read_to_string(task_dir.join("dash_vod_segments.json")) else {
            return Self {
                records: HashMap::new(),
            };
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Self {
                records: HashMap::new(),
            };
        };
        if value.get("version").and_then(|item| item.as_u64()) != Some(1) {
            return Self {
                records: HashMap::new(),
            };
        };
        let mut records = HashMap::new();
        if let Some(map) = value.get("files").and_then(|item| item.as_object()) {
            for (slot, record) in map {
                let identity = record
                    .get("identity")
                    .and_then(|item| item.as_str())
                    .unwrap_or("")
                    .to_string();
                let size = record
                    .get("size")
                    .and_then(|item| item.as_u64())
                    .unwrap_or(0);
                if !identity.is_empty() && size > 0 {
                    records.insert(slot.clone(), (identity, size));
                }
            }
        }
        Self { records }
    }

    pub(super) fn can_reuse(&self, slot: &str, identity: &str, size: u64) -> bool {
        if size == 0 {
            return false;
        }
        match self.records.get(slot) {
            Some((saved, saved_size)) => saved == identity && *saved_size == size,
            None => false,
        }
    }

    pub(super) fn remember(&mut self, slot: &str, identity: &str, size: u64) {
        if identity.is_empty() || size == 0 {
            return;
        }
        self.records
            .insert(slot.to_string(), (identity.to_string(), size));
    }

    pub(super) fn save(&self, task_dir: &Path) -> Result<(), String> {
        let mut files = serde_json::Map::new();
        for (slot, (identity, size)) in &self.records {
            files.insert(
                slot.clone(),
                serde_json::json!({ "identity": identity, "size": size }),
            );
        }
        let payload = serde_json::json!({
            "version": 1,
            "files": files,
        });
        crate::media::checkpoint::write_text_atomic(
            &task_dir.join("dash_vod_segments.json"),
            &payload.to_string(),
        )?;
        #[cfg(unix)]
        fs::File::open(task_dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resume_or_fetch(
    url: &str,
    range: Option<ByteRange>,
    headers: &HashMap<String, String>,
    proxy: &str,
    dest: &Path,
    control: &Path,
    task_dir: &Path,
    kind: &str,
    slot: &str,
    representation: &str,
    mime: &str,
    checkpoint: bool,
    vod: &mut DashCheckpoint,
    retry: RetryPolicy,
) -> Result<PathBuf, SegmentError> {
    let rel = relative_posix(task_dir, dest);
    let identity = dash_file_identity(kind, slot, representation, url, range, mime);
    let size = dest.metadata().map(|meta| meta.len()).unwrap_or(0);
    if dest.is_file() && vod.can_reuse(&rel, &identity, size) {
        if checkpoint {
            vod.remember(&rel, &identity, size);
            vod.save(task_dir)?;
        }
        crate::media::preview::mark_ready(task_dir, dest)?;
        return Ok(dest.to_path_buf());
    }
    // Invalidate the old identity on disk before replacing any bytes. A failed
    // transfer can leave a full-length partial file; an older checkpoint must
    // never authorize it after a restart or a manifest/range change.
    if vod.records.remove(&rel).is_some() {
        vod.save(task_dir)?;
    }
    crate::media::preview::reset_ready(task_dir, dest)?;
    let _ = crate::media::preview::flush_ready(task_dir);
    download_one(url, range, headers, proxy, dest, control, retry)?;
    if checkpoint {
        vod.remember(
            &rel,
            &identity,
            dest.metadata().map(|meta| meta.len()).unwrap_or(0),
        );
        vod.save(task_dir)?;
    }
    crate::media::preview::mark_ready(task_dir, dest)?;
    Ok(dest.to_path_buf())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_dash_ranged_segment(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    output: &Path,
    control: &Path,
    start: u64,
    length: u64,
) -> Result<PathBuf, crate::http_engine::MediaTransferError> {
    use crate::http_engine::{EngineError, Job, MediaTransferError};
    match read_control(control).as_str() {
        "cancel" => return Err(EngineError::Cancel.into()),
        "pause" => return Err(EngineError::Pause.into()),
        _ => {}
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = output.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "DASH 分片路径无效")
    })?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(".part");
    let temporary = output.with_file_name(temporary_name);
    let result = (|| -> Result<PathBuf, MediaTransferError> {
        let job = Job {
            url: url.to_string(),
            headers: headers.clone(),
            output: temporary.clone(),
            connections: 1,
            chunk_bytes: 64 * 1024,
            total: 0,
            sequential: true,
            resume_from: 0,
            proxy: proxy.to_string(),
            resource_key: url.to_string(),
            etag: String::new(),
            last_modified: String::new(),
            control: control.to_path_buf(),
            progress: PathBuf::new(),
            method: "GET".into(),
            body_path: PathBuf::new(),
            mirrors: Vec::new(),
            replay_json: crate::credentials::scoped_replay_json(),
            curl_body_limit: Some(length),
            range_stop: None,
            installer_download: false,
            origin_boundary: String::new(),
        };
        crate::http_engine::download_bytes_range(&job, start, length)?;
        match read_control(control).as_str() {
            "pause" => return Err(EngineError::Pause.into()),
            "cancel" => return Err(EngineError::Cancel.into()),
            _ => {}
        }
        crate::atomic_replace::replace_file(&temporary, output)?;
        Ok(output.to_path_buf())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_dash_segment_with_retry(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    path: &Path,
    control: &Path,
    byterange: Option<(u64, u64)>,
    sync: bool,
    policy: RetryPolicy,
) -> Result<PathBuf, SegmentError> {
    let mut retry = policy.start();
    loop {
        if read_control(control) != "run" {
            return Err(control_stop_error(control).into());
        }
        let save_result = match byterange {
            Some((start, length)) => {
                save_dash_ranged_segment(url, headers, proxy, path, control, start, length)
            }
            None => crate::media::transfer::save_segment(
                url, headers, proxy, path, control, None, None, sync,
            ),
        };
        match save_result {
            Ok(saved) => return Ok(saved),
            Err(error) => {
                if read_control(control) != "run" {
                    return Err(control_stop_error(control).into());
                }
                let message = error.to_string();
                let skippable = policy.skips_exhausted_segments()
                    && crate::media::transfer::is_live_gap_error(&error);
                let exhausted = if crate::media::transfer::is_retryable_segment_error(&error) {
                    match retry.next_delay() {
                        Some(delay) => {
                            sleep_checked(delay, || {
                                if read_control(control) == "run" {
                                    Ok(())
                                } else {
                                    Err(control_stop_error(control))
                                }
                            })?;
                            continue;
                        }
                        None => format!("{message}（已重试 {} 次）", retry.retries()),
                    }
                } else {
                    message
                };
                return Err(if skippable {
                    SegmentError::Skippable(exhausted)
                } else {
                    SegmentError::Fatal(exhausted)
                });
            }
        }
    }
}
