//! Segments.

use super::*;

/// FFmpeg 流复制时可能跳过坏包仍返回成功。在拼接前检查点播 TS，
/// 只采样首尾，遇到时间戳相同的候选才比较完整内容。
pub(super) fn validate_vod_ts(
    entries: &[TimelineEntry],
    vod: &mut VodCheckpoint,
    dir: &Path,
    control: &Path,
) -> Result<(), String> {
    use super::super::start_time::ts_clock_range;
    use crate::checksum::{hash_file, Algorithm::Sha256};
    use std::io::{Read, Seek, SeekFrom};
    const PACKET: usize = 188;
    const WINDOW: usize = PACKET * 128;
    let mut buffer = vec![0; 2 * WINDOW];
    let mut invalid = Vec::new();
    for group in entries.chunk_by(|_, next| !next.discontinuity) {
        let mut starts = HashMap::new();
        let mut unknown = Vec::new();
        let mut short = Vec::new();
        let mut has_regular_timing = false;
        for entry in group {
            if entry.init_map_path.is_some()
                || entry.part_index.is_some()
                || !extension(&entry.uri).eq_ignore_ascii_case("ts")
            {
                continue;
            }
            check_live_control(control)?;
            let mut file = fs::File::open(&entry.path).map_err(|e| e.to_string())?;
            let size = file.metadata().map_err(|e| e.to_string())?.len();
            let whole = size <= buffer.len() as u64;
            let sample = if whole {
                let sample = &mut buffer[..size as usize];
                file.read_exact(sample).map_err(|e| e.to_string())?;
                sample
            } else {
                // 高码率分片的开头可能只有一帧，需要尾部时间戳才能估算跨度。
                file.read_exact(&mut buffer[..WINDOW])
                    .and_then(|_| file.seek(SeekFrom::End(-(WINDOW as i64))))
                    .and_then(|_| file.read_exact(&mut buffer[WINDOW..]))
                    .map_err(|e| e.to_string())?;
                &mut buffer[..]
            };
            if sample.iter().all(|&b| b == 0) {
                invalid.push(entry);
                continue;
            }
            // 部分站点用 .ts 网址提供其他封装，不对未识别的数据套用 TS 时钟规则。
            if sample.len() < PACKET * 2 || sample[0] != 0x47 || sample[PACKET] != 0x47 {
                unknown.push(entry);
                continue;
            }
            if !size.is_multiple_of(PACKET as u64)
                || sample.as_chunks::<PACKET>().0.iter().any(|p| p[0] != 0x47)
            {
                invalid.push(entry);
                continue;
            }
            let Some((start, span)) = ts_clock_range(sample) else {
                if whole {
                    unknown.push(entry);
                }
                continue;
            };
            if entry.duration >= 0.75 {
                let fraction = span as f64 / (entry.duration * 90_000.0);
                has_regular_timing |= fraction >= 0.5;
                if fraction < 0.25
                    && (whole
                        || sample
                            .as_chunks::<WINDOW>()
                            .0
                            .iter()
                            .all(|window| ts_clock_range(window).is_some()))
                {
                    short.push(entry);
                }
            }
            if let Some(previous) = starts.insert((start, size), entry) {
                if previous.uri != entry.uri
                    && hash_file(&previous.path, Sha256)? == hash_file(&entry.path, Sha256)?
                {
                    invalid.extend([previous, entry]);
                }
            }
        }
        if !starts.is_empty() {
            invalid.extend(unknown);
        }
        // 低帧率视频可能每段只有一帧，需有同一连续区间的正常时间跨度作对照。
        if has_regular_timing {
            invalid.extend(short);
        }
    }
    if let Some(first) = invalid.first() {
        // 只撤销可疑分片的复用资格。下次重试会重新请求它们。
        let ids: HashSet<_> = invalid.iter().map(|item| item.identity.as_str()).collect();
        vod.records.retain(|_, (id, _)| !ids.contains(id.as_str()));
        vod.save(dir)?;
        return Err(format!(
            "HLS 分片损坏、截断或异常重复（序号 {}），请重试下载",
            first.media_sequence
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_segments(
    segments: Vec<Segment>,
    headers: &HashMap<String, String>,
    proxy: &str,
    task_dir: &Path,
    control: &Path,
    live: bool,
    sequence_offset: u64,
    vod: &VodCheckpoint,
    next_slot: &mut usize,
    key_cache: &mut HashMap<String, Vec<u8>>,
    map_cache: &mut HashMap<String, PathBuf>,
) -> Result<Vec<PreparedSegment>, String> {
    let seg_dir = task_dir.join("segments");
    let mut prepared = Vec::new();
    for segment in segments {
        match read_control(control).as_str() {
            "cancel" => return Err("canceled".into()),
            "pause" => return Err("paused".into()),
            "finish" if live => return Err("finish".into()),
            _ => {}
        }
        let slot = *next_slot;
        *next_slot = next_slot.saturating_add(1);
        let timeline_sequence = if live {
            sequence_offset.saturating_add(segment.media_sequence)
        } else {
            segment.media_sequence
        };
        let identity = if live {
            live_segment_identity(&segment, sequence_offset)
        } else {
            segment_identity(&segment)
        };
        let name = format!("{:06}.{}", slot, extension(&segment.uri));
        let output = seg_dir.join(name);
        let (path, needs_download) = if live {
            (output, true)
        } else {
            match resume_segment_path(&seg_dir, slot, &segment.uri) {
                Some(existing) if vod.can_reuse(slot, &identity, file_len(&existing)) => {
                    (existing, false)
                }
                // An on-disk segment that carries no matching checkpoint record
                // is never trusted.  A run killed between `fs::write(output, ..)`
                // and `vod.save(...)` leaves a complete-looking file behind, and
                // a playlist change reuses slot numbers, so reusing it anywhere
                // silent-splices stale or truncated bytes into the output.
                Some(existing) => {
                    let _ = fs::remove_file(existing);
                    (output, true)
                }
                None => (output, true),
            }
        };
        let init_map_path = match &segment.init_map {
            Some(init_map) => Some(ensure_init_map(
                init_map, headers, proxy, &seg_dir, control, key_cache, map_cache,
            )?),
            None => None,
        };
        let key_bytes = if needs_download {
            match &segment.key {
                Some(key) => Some(load_key(key, headers, proxy, control, key_cache)?),
                None => None,
            }
        } else {
            None
        };
        prepared.push(PreparedSegment {
            segment,
            identity,
            timeline_sequence,
            slot,
            path,
            init_map_path,
            key_bytes,
            needs_download,
        });
    }
    Ok(prepared)
}

/// Called with segment files that were just made durable; it records them in
/// the resume checkpoint.
pub(super) type DurableSegments<'a> = &'a (dyn Fn(&[PathBuf]) -> Result<(), String> + Sync);

/// Commits one batch: fsync, then the checkpoint callback. A batch that could
/// not be made durable is dropped from `completed`, so nothing vouches for it
/// and a resumed run downloads it again.
pub(super) fn commit_segment_batch(
    batch: &[PathBuf],
    durable: DurableSegments<'_>,
    completed: &Mutex<HashSet<PathBuf>>,
) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }
    if let Err(error) = sync_segment_files(batch) {
        if let Ok(mut completed) = completed.lock() {
            for path in batch {
                completed.remove(path);
            }
        }
        return Err(error);
    }
    // A failed checkpoint write is not fatal: the stop/finish path writes the
    // checkpoint again for every durable segment.
    if let Err(error) = durable(batch) {
        eprintln!("HLS segment checkpoint update failed: {error}");
    }
    Ok(())
}

/// Live segments that stayed unavailable for their whole retry budget, by
/// path, with the last error. The recording leaves a gap for them.
pub(super) type SkippedSegments = HashMap<PathBuf, String>;

/// Returns the segment files that actually landed, the live segments that were
/// skipped, plus the first error.
///
/// The caller persists the VOD checkpoint for the landed segments even when the
/// run is stopping, so a segment that completed before a pause is not
/// re-downloaded on resume -- which is what the reused-segment contract needs.
///
/// With `durable` (VOD), segments are not fsynced one by one: they are synced
/// in bounded groups (file count, bytes and age), and each group is passed to `durable` for the
/// checkpoint. Before returning, every remaining landed segment is synced, so
/// every path in the returned set is durable. Without it (live), each segment
/// is synced before it is published, as before.
#[allow(clippy::too_many_arguments)]
pub(super) fn download_prepared_segments(
    prepared: &[PreparedSegment],
    audio: &[PreparedSegment],
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    concurrency: usize,
    progress: Option<(&Path, u64, u64, u64, bool)>,
    on_completed: &(dyn Fn(&HashSet<PathBuf>) + Sync),
    durable: Option<DurableSegments<'_>>,
    retry: RetryPolicy,
) -> (HashSet<PathBuf>, SkippedSegments, Option<String>) {
    let video_durations: Vec<_> = prepared.iter().map(|item| item.segment.duration).collect();
    let audio_durations: Vec<_> = audio.iter().map(|item| item.segment.duration).collect();
    let queue: VecDeque<SegmentWork> =
        crate::media::preview::segment_order(&video_durations, &audio_durations)
            .into_iter()
            .map(|(is_audio, index)| {
                if is_audio {
                    &audio[index]
                } else {
                    &prepared[index]
                }
            })
            .filter(|item| item.needs_download)
            .map(|item| SegmentWork {
                segment: item.segment.clone(),
                path: item.path.clone(),
                key_bytes: item.key_bytes.clone(),
            })
            .collect();
    let reused = prepared
        .iter()
        .chain(audio)
        .filter(|item| !item.needs_download)
        .count() as u64;
    on_completed(&HashSet::new());
    if let Some((path, bytes, previous, total, live)) = progress {
        crate::http_engine::write_media_progress(
            path,
            bytes
                + prepared
                    .iter()
                    .chain(audio)
                    .filter(|item| !item.needs_download)
                    .map(|item| file_len(&item.path))
                    .sum::<u64>(),
            previous + reused,
            total,
            live,
        );
    }
    if queue.is_empty() {
        match read_control(control).as_str() {
            "cancel" => return (HashSet::new(), HashMap::new(), Some("canceled".into())),
            "pause" => return (HashSet::new(), HashMap::new(), Some("paused".into())),
            "finish" if durable.is_none() => {
                return (HashSet::new(), HashMap::new(), Some("finish".into()))
            }
            _ => return (HashSet::new(), HashMap::new(), None),
        }
    }
    let worker_count = concurrency.min(queue.len()).max(1);
    let queue = Arc::new(Mutex::new(queue));
    let errors = Arc::new(Mutex::new(Vec::new()));
    let completed: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    let skipped: Mutex<SkippedSegments> = Mutex::new(HashMap::new());
    let batch = Mutex::new(SegmentBatch::default());
    let network_scope = media_network_scope();
    let replay = crate::credentials::scoped_replay_json();
    let throttle = crate::net_policy::current_throttle_context();
    // VOD 一次提交全部分片；不能等整批结束后才报告下载字节。
    let downloaded = Mutex::new((
        progress.map_or(0, |(_, bytes, _, _, _)| bytes)
            + prepared
                .iter()
                .chain(audio)
                .filter(|item| !item.needs_download)
                .map(|item| file_len(&item.path))
                .sum::<u64>(),
        reused,
    ));
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            let errors = Arc::clone(&errors);
            let completed = Arc::clone(&completed);
            let replay = replay.clone();
            let network_scope = network_scope.clone();
            let network_policy = crate::net_policy::current_network_policy();
            let throttle = throttle.clone();
            let downloaded = &downloaded;
            let batch = &batch;
            let skipped = &skipped;
            scope.spawn(move || {
                let _network = set_media_network_scope(network_scope);
                crate::net_policy::with_network_policy(network_policy, || {
                    crate::net_policy::with_throttle_context(throttle, || {
                        crate::with_replay_json(&replay, || loop {
                            match read_control(control).as_str() {
                                "cancel" => {
                                    if let Ok(mut queue) = queue.lock() {
                                        queue.clear();
                                    }
                                    if let Ok(mut errors) = errors.lock() {
                                        errors.push("canceled".into());
                                    }
                                    break;
                                }
                                "pause" => {
                                    if let Ok(mut queue) = queue.lock() {
                                        queue.clear();
                                    }
                                    if let Ok(mut errors) = errors.lock() {
                                        errors.push("paused".into());
                                    }
                                    break;
                                }
                                "finish" if durable.is_none() => {
                                    if let Ok(mut queue) = queue.lock() {
                                        queue.clear();
                                    }
                                    if let Ok(mut errors) = errors.lock() {
                                        errors.push("finish".into());
                                    }
                                    break;
                                }
                                _ => {}
                            }
                            let work = queue.lock().ok().and_then(|mut queue| {
                                if let Some(priority) = control
                                    .parent()
                                    .and_then(crate::media::preview::priority_file)
                                {
                                    if let Some(index) =
                                        queue.iter().position(|work| work.path == priority)
                                    {
                                        queue.rotate_left(index);
                                    }
                                }
                                queue.pop_front()
                            });
                            let Some(work) = work else {
                                break;
                            };
                            match download_segment(
                                &work.segment,
                                headers,
                                proxy,
                                &work.path,
                                control,
                                work.key_bytes.as_ref(),
                                work.segment.key.as_ref(),
                                work.segment.media_sequence,
                                durable.is_none(),
                                retry,
                            ) {
                                Ok(_) => {
                                    if let Some(root) = control.parent() {
                                        if let Err(error) =
                                            crate::media::preview::mark_ready(root, &work.path)
                                        {
                                            if let Ok(mut queue) = queue.lock() {
                                                queue.clear();
                                            }
                                            if let Ok(mut errors) = errors.lock() {
                                                errors.push(error);
                                            }
                                            break;
                                        }
                                    }
                                    if let Ok(mut completed) = completed.lock() {
                                        completed.insert(work.path.clone());
                                        on_completed(&completed);
                                    }
                                    if let Some(durable) = durable {
                                        let due = batch.lock().ok().and_then(|mut batch| {
                                            batch.push(work.path.clone(), file_len(&work.path))
                                        });
                                        if let Some(due) = due {
                                            if let Err(error) =
                                                commit_segment_batch(&due, durable, &completed)
                                            {
                                                if let Ok(mut queue) = queue.lock() {
                                                    queue.clear();
                                                }
                                                if let Ok(mut errors) = errors.lock() {
                                                    errors.push(error);
                                                }
                                                break;
                                            }
                                        }
                                    }
                                    if let Some((path, _, previous, total, live)) = progress {
                                        if let Ok(mut bytes) = downloaded.lock() {
                                            bytes.0 += file_len(&work.path);
                                            bytes.1 += 1;
                                            crate::http_engine::write_media_progress(
                                                path,
                                                bytes.0,
                                                previous + bytes.1,
                                                total,
                                                live,
                                            );
                                        }
                                    }
                                }
                                Err(SegmentError::Skippable(error)) => {
                                    // 直播：窗口已滑走或持续不可用的分片留缺口，继续录制后续分片。
                                    if let Ok(mut skipped) = skipped.lock() {
                                        skipped.insert(work.path.clone(), error);
                                    }
                                }
                                Err(SegmentError::Fatal(error)) => {
                                    // 已完成的分片仍正常记入 checkpoint；失败后不再派发新分片。
                                    if let Ok(mut queue) = queue.lock() {
                                        queue.clear();
                                    }
                                    if let Ok(mut errors) = errors.lock() {
                                        errors.push(error);
                                    }
                                    break;
                                }
                            }
                        })
                    })
                });
            });
        }
    });
    // Pause, cancel and failure keep completed segments: sync what is still
    // pending so every returned path is durable before the caller vouches for it.
    if let Some(durable) = durable {
        let remaining = batch
            .lock()
            .map(|mut batch| batch.take())
            .unwrap_or_default();
        if let Err(error) = commit_segment_batch(&remaining, durable, &completed) {
            if let Ok(mut errors) = errors.lock() {
                errors.push(error);
            }
        }
    }
    if let Some(root) = control.parent() {
        let _ = crate::media::preview::flush_ready(root);
    }
    let completed = completed
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let skipped = skipped.into_inner().unwrap_or_default();
    let errors = errors.lock().map(|guard| guard.clone()).unwrap_or_default();
    if read_control(control) == "cancel" || errors.iter().any(|err| err == "canceled") {
        return (completed, skipped, Some("canceled".into()));
    }
    let mut error = errors
        .iter()
        .find(|err| *err != "paused" && *err != "finish")
        .or_else(|| errors.iter().find(|err| *err == "paused"))
        .or_else(|| errors.first())
        .cloned();
    if error.is_none() {
        match read_control(control).as_str() {
            "pause" => error = Some("paused".into()),
            "finish" if durable.is_none() => error = Some("finish".into()),
            _ => {}
        }
    }
    if error.is_none() {
        if let Some(missing) = prepared
            .iter()
            .chain(audio)
            .find(|item| !skipped.contains_key(&item.path) && file_len(&item.path) == 0)
        {
            error = Some(format!("HLS 分片下载结果为空: {}", missing.segment.uri));
        }
    }
    (completed, skipped, error)
}

pub(super) fn is_retryable_key_status(status: u16) -> bool {
    retryable_http_status(status) || (500..=599).contains(&status)
}

pub(super) fn is_retryable_key_error(error: &EngineError) -> bool {
    if matches!(
        error,
        EngineError::Pause | EngineError::Cancel | EngineError::RangeUnsupported(_)
    ) {
        return false;
    }
    let message = error.to_string();
    if message.contains("exceeds")
        || message.contains("长度")
        || message.contains("private network")
        || message.contains("blocked")
    {
        return false;
    }
    !extract_http_status(&message).is_some_and(|status| !is_retryable_key_status(status))
}

pub(super) fn load_key(
    key: &MediaKey,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    cache: &mut HashMap<String, Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let cache_key = key.uri.clone();
    if let Some(bytes) = cache.get(&cache_key) {
        return Ok(bytes.clone());
    }
    let check = || {
        if control.as_os_str().is_empty() {
            Ok(())
        } else {
            check_live_control(control)
        }
    };
    let mut retry = RetryPolicy::vod().start();
    loop {
        check()?;
        let message = match fetch_hls_bytes_limited(&key.uri, headers, proxy, 16) {
            Ok((status, bytes)) if status == 200 || status == 206 => {
                if bytes.len() != 16 {
                    return Err(format!(
                        "AES-128 key 长度必须为 16 字节，实际为 {}",
                        bytes.len()
                    ));
                }
                cache.insert(cache_key, bytes.clone());
                return Ok(bytes);
            }
            Ok((status, _)) => {
                let message = format!("HLS key HTTP {status}");
                if !is_retryable_key_status(status) {
                    return Err(message);
                }
                message
            }
            Err(error) => {
                let message = error.to_string();
                if !is_retryable_key_error(&error) {
                    return Err(message);
                }
                message
            }
        };
        let Some(delay) = retry.next_delay() else {
            return Err(message);
        };
        sleep_checked(delay, check)?;
    }
}

pub(super) fn ensure_init_map(
    init_map: &InitMap,
    headers: &HashMap<String, String>,
    proxy: &str,
    seg_dir: &Path,
    control: &Path,
    key_cache: &mut HashMap<String, Vec<u8>>,
    map_cache: &mut HashMap<String, PathBuf>,
) -> Result<PathBuf, String> {
    let identity = init_map_identity(init_map);
    if let Some(path) = map_cache.get(&identity).filter(|path| file_len(path) > 0) {
        return Ok(path.clone());
    }
    let suffix = &identity[..16.min(identity.len())];
    let path = seg_dir.join(format!("init-{suffix}.{}", extension(&init_map.uri)));
    // 磁盘上的旧文件没有完成凭据，可能是上次写盘/解密失败留下的残片。
    // 仅 map_cache 中本次运行成功落盘的条目可以复用。
    let encryption = if let Some(key) = &init_map.key {
        let key_bytes = load_key(key, headers, proxy, control, key_cache)?;
        let iv = key.iv.ok_or("AES-128 HLS MAP 缺少显式 IV")?;
        Some((key_bytes, iv))
    } else {
        None
    };
    save_segment(
        &init_map.uri,
        headers,
        proxy,
        &path,
        control,
        init_map.byterange,
        encryption.as_ref().map(|(key, iv)| (key.as_slice(), *iv)),
        true,
    )
    .map_err(|error| error.to_string())?;
    map_cache.insert(identity, path.clone());
    Ok(path)
}

pub(super) fn init_map_identity(init_map: &InitMap) -> String {
    let payload = serde_json::json!({
        "url": stable_media_url(&init_map.uri),
        "range": init_map.byterange,
        "key": init_map.key.as_ref().map(|key| stable_media_url(&key.uri)),
        "iv": init_map
            .key
            .as_ref()
            .and_then(|key| key.iv)
            .map(hex::encode),
    });
    crate::crypto_lite::sha256_hex(payload.to_string().as_bytes())
}

pub(super) fn segment_identity(segment: &Segment) -> String {
    let base = vod_segment_identity(
        segment,
        segment.media_sequence,
        segment.key.as_ref(),
        segment
            .init_map
            .as_ref()
            .map(|init_map| init_map.uri.as_str()),
    );
    let map = segment
        .init_map
        .as_ref()
        .map(init_map_identity)
        .unwrap_or_default();
    crate::crypto_lite::sha256_hex(
        serde_json::json!({ "segment": base, "init_map": map })
            .to_string()
            .as_bytes(),
    )
}

pub(super) fn live_segment_identity(segment: &Segment, sequence_offset: u64) -> String {
    let base = segment_identity(segment);
    if sequence_offset == 0 {
        return base;
    }
    crate::crypto_lite::sha256_hex(
        serde_json::json!({ "epoch_offset": sequence_offset, "segment": base })
            .to_string()
            .as_bytes(),
    )
}
