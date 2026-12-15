//! Publication.

use super::*;

impl CoreCoordinator {
    pub(super) fn delete_task_files(&self, task_id: &str) -> Result<(), String> {
        let (spec, published) = {
            let core = self.lock()?;
            let spec = core
                .task_spec(task_id)
                .cloned()
                .ok_or_else(|| format!("unknown task {task_id}"))?;
            let completed = core
                .snapshot(task_id)
                .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"));
            let paths = TaskPaths::for_task(task_id, &spec)?;
            validate_owned_task_directory(&paths)?;
            let published = if completed || paths.task_dir().join("published.path").is_file() {
                Some(resolved_task_output(&core, task_id, &paths))
            } else {
                None
            };
            (spec, published)
        };
        let paths = TaskPaths::for_task(task_id, &spec)?;
        // 改名后的产物属于此任务，原始同名文件属于其他任务；未发布的任务没有成品可删。
        stop_task_cast(self, task_id)?;
        stop_task_player(self, task_id)?;
        if let Some(published) = published {
            if !published_path_allowed(&published, &paths) {
                return Err("拒绝删除任务输出根目录".into());
            }
            remove_task_artifact(&published)?;
        }
        remove_owned_task_directory(&paths, None)
    }

    pub(super) fn cleanup_task_cache(&self, task_id: &str) -> Result<(), String> {
        let (paths, published) = {
            let core = self.lock()?;
            let spec = core
                .task_spec(task_id)
                .ok_or_else(|| format!("unknown task {task_id}"))?;
            let paths = TaskPaths::for_task(task_id, spec)?;
            let published = if paths.task_dir().join("published.path").is_file()
                || core
                    .snapshot(task_id)
                    .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"))
            {
                Some(resolved_task_output(&core, task_id, &paths))
            } else {
                None
            };
            (paths, published)
        };
        stop_task_cast(self, task_id)?;
        stop_task_player(self, task_id)?;
        remove_owned_task_directory(&paths, published.as_deref())
    }
}

pub(super) fn output_policy(core: &Arc<Mutex<PersistentCore>>) -> (String, bool) {
    let Ok(guard) = core.lock() else {
        return ("rename".into(), true);
    };
    (
        guard
            .store()
            .setting_string("existing_file_policy", "rename")
            .unwrap_or_else(|_| "rename".into()),
        keep_temp_files_setting(&guard).unwrap_or(true),
    )
}

pub(super) fn scan_payloads(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    payloads: &[PathBuf],
    actual: u64,
) -> Result<(), String> {
    let (enabled, template, fail_on_threat) = {
        let guard = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
        let store = guard.store();
        (
            store.setting_bool("av_scan_enabled", false)?,
            store.setting_string("av_scan_command", "")?,
            store.setting_bool("av_scan_fail_on_threat", true)?,
        )
    };
    if !enabled {
        return Ok(());
    }
    mark_progress(core, task_id, actual, Some(actual), "av_scan", "checking")?;
    let mut threat_seen = false;
    for payload in payloads {
        ensure_publish_allowed(&paths.control)?;
        let result = crate::av_scan::scan_file(payload, &template);
        // A later clean file must not hide a threat the user chose to allow.
        if !threat_seen || result.state == "error" {
            core.lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?
                .set_av_scan_result(
                    task_id,
                    AvScanStatus {
                        state: result.state.clone(),
                        engine: result.engine.clone(),
                        detail: result.detail.clone(),
                    },
                )?;
        }
        // Scanner failure is unknown safety, independent of the threat policy.
        if result.state == "error" {
            return Err(format!("av_scan_error: {}", result.detail));
        }
        if result.state == "threat" && fail_on_threat {
            return Err(format!("av_threat: {}", result.detail));
        }
        threat_seen |= result.state == "threat";
    }
    Ok(())
}

pub(super) fn complete_payload(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    payload: &Path,
    spec: &TaskSpec,
) -> Result<(), String> {
    ensure_publish_allowed(&paths.control)?;
    reject_html_media_payload(payload, spec)?;
    let actual = fs::metadata(payload)
        .map_err(|error| error.to_string())?
        .len();
    mark_progress(
        core,
        task_id,
        actual,
        spec.expected_size.or(Some(actual)),
        "checking",
        "checking",
    )?;
    if let Some(expected) = spec.expected_size {
        if actual != expected {
            mark_progress(core, task_id, actual, Some(expected), "size", "checking")?;
            return Err(format!("size mismatch: expected {expected}, got {actual}"));
        }
    }
    if let Some(checksum) = spec
        .checksum
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        match crate::checksum::verify_file_result(payload, checksum) {
            Ok(Some(result)) => {
                core.lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?
                    .set_checksum_result(
                        task_id,
                        result.algorithm,
                        result.actual.clone(),
                        result.verified,
                    )?;
                if !result.verified {
                    mark_progress(core, task_id, actual, Some(actual), "checksum", "checking")?;
                    return Err(format!(
                        "checksum mismatch: expected {}, got {}",
                        result.expected, result.actual
                    ));
                }
            }
            Ok(None) => {}
            Err(error) => {
                mark_progress(core, task_id, actual, Some(actual), "checksum", "checking")?;
                return Err(error);
            }
        }
    }
    scan_payloads(core, task_id, paths, &[payload.to_path_buf()], actual)?;
    let (policy, keep_temp) = output_policy(core);
    let policy = if spec.preserve_existing_output {
        "rename"
    } else {
        &policy
    };
    let download_subtitles = core
        .lock()
        .ok()
        .and_then(|guard| guard.store().setting_bool("download_subtitles", true).ok())
        .unwrap_or(true);
    // Everything from here on runs after the payload is already at its final
    // location, so a store or power-action failure in this tail must not turn a
    // finished download into a failed task: the caller would mark it failed and
    // re-queue it, downloading a file the user already has while the on-disk state
    // contradicts the reported status. finish_published_task logs instead.
    ensure_publish_allowed(&paths.control)?;
    let metadata = fs::read(paths.progress.with_extension("response.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    let destination = crate::output_path::typed_output_path(
        payload,
        &paths.final_output,
        metadata
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or(&spec.mime_type),
        metadata
            .get("content_disposition")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let published = crate::output_path::publish_file(payload, &destination, policy, keep_temp)?;
    remember_published(paths, &published);
    // Returns Ok by construction; the signature keeps the "must never fail" contract
    // visible and lets the regression test assert it directly.
    finish_published_task(core, task_id, paths, &published, spec, download_subtitles)
}

pub(super) fn reject_html_media_payload(payload: &Path, spec: &TaskSpec) -> Result<(), String> {
    let mime = spec.mime_type.to_ascii_lowercase();
    let extension = Path::new(&spec.filename)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !mime.starts_with("video/")
        && !mime.starts_with("audio/")
        && !matches!(
            extension.as_str(),
            "mp4"
                | "m4v"
                | "mkv"
                | "webm"
                | "mov"
                | "avi"
                | "ts"
                | "mp3"
                | "m4a"
                | "aac"
                | "ogg"
                | "opus"
                | "flac"
                | "wav"
        )
    {
        return Ok(());
    }
    // 登录页常以 HTTP 200 返回；只读文件头，不能把它作为媒体成品发布。
    let mut prefix = [0u8; 4096];
    let size = fs::File::open(payload)
        .and_then(|mut file| file.read(&mut prefix))
        .map_err(|error| format!("读取媒体文件头失败: {error}"))?;
    let text = String::from_utf8_lossy(&prefix[..size]);
    let text = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if [
        "<!doctype html",
        "<html",
        "<head",
        "<body",
        "<script",
        "<form",
    ]
    .iter()
    .any(|tag| text.starts_with(tag))
    {
        return Err(
            "服务器返回了 HTML 登录页或错误页，未保存为媒体；请登录原网页并重新识别链接后重试"
                .into(),
        );
    }
    Ok(())
}

/// Finishes a task whose payload is already published at `published`.
///
/// Every step is best effort and none of them is allowed to fail the task, for the
/// reasons spelled out at the call site. The Core mutex is deliberately not held
/// across the MOTW write or the subtitle copy: `publish_file` may already have
/// copied the whole payload (a different volume, or `keep_temp_files`), and every
/// other worker plus every IPC request takes this same mutex.
///
pub(super) fn finish_published_task(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    published: &Path,
    spec: &TaskSpec,
    download_subtitles: bool,
) -> Result<(), String> {
    let total = fs::metadata(published).ok().map(|meta| meta.len());
    crate::motw::mark_downloaded_file(published, &spec.url);
    let mut keep_subtitles = false;
    if download_subtitles {
        if let Err(error) = copy_subtitle_sidecars(&paths.task_dir(), published) {
            keep_subtitles = true;
            let _ = writeln!(
                std::io::stderr(),
                "v7 task {task_id} subtitle copy failed: {error}"
            );
        }
    }
    // 与开始播放串行，避免播放器刚挂载分片就被收尾删除。
    let mut player_state = player_ui_state()
        .lock()
        .map_err(|_| "player session lock".to_string());
    let mut thumbnail_guard = None;
    let playback_released = match player_state.as_mut() {
        Ok(state) if state.active && state.task_id == task_id => {
            let result = crate::player_thumbnail::cancel_and_wait().and_then(|guard| {
                thumbnail_guard = Some(guard);
                shared_player().and_then(|player| {
                    player.finish_download(&published.to_string_lossy(), &state.title)
                })
            });
            if result.is_ok() {
                state.release_mount();
            }
            result
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error.clone()),
    };
    let mut recorded = false;
    let mut cast_cache_retained = false;
    crate::progress_facts::refresh(crate::progress_facts::core_key(core), task_id);
    // 先持久化实际成品路径；只有记录成功，才能删除 published.path 恢复信息。
    match lock_core(core) {
        Ok(mut guard) => {
            let saved = guard.set_output_path(task_id, published.to_string_lossy().into_owned());
            if let Err(error) = &saved {
                let _ = writeln!(
                    std::io::stderr(),
                    "v7 task {task_id} was published but recording its output path failed: {error}"
                );
            }
            let completed =
                guard.settle_progress(task_id, total.unwrap_or(0), total, "finished", "completed");
            recorded = saved.is_ok() && completed.is_ok();
            if let Some(server) = SHARED_CAST_MEDIA.get() {
                cast_cache_retained = server.complete_download(&paths.task_dir(), published);
            }
            if let Err(error) = completed {
                let _ = writeln!(
                    std::io::stderr(),
                    "v7 task {task_id} was published but publishing its completion failed: {error}"
                );
            }
        }
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "v7 task {task_id} was published but accessing Core failed: {error}"
            );
        }
    }
    // 完成状态和成品路径在播放器锁内持久化；后续播放只能挂载成品。
    // 递归清理可能被慢盘或杀毒扫描拖住，不能继续占用所有播放控制共用的锁。
    drop(player_state);
    drop(thumbnail_guard);
    let keep_temp = keep_temp_files(core);
    if !keep_temp {
        let cleanup = playback_released.and_then(|_| {
            if !recorded {
                return Err("成品状态未能保存，保留缓存以便恢复".to_string());
            }
            #[cfg(test)]
            BEFORE_COMPLETED_CACHE_CLEANUP.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
            // A receiver may still be reading the original HLS/DASH segments.
            // Release that cache when its cast mount is stopped or replaced.
            if cast_cache_retained {
                return Ok(());
            }
            cleanup_completed_media(paths, published, keep_subtitles)?;
            if !keep_subtitles {
                cleanup_task_metadata(paths)?;
            }
            Ok(())
        });
        if let Err(error) = cleanup {
            let _ = writeln!(
                std::io::stderr(),
                "v7 task {task_id} cache cleanup failed: {error}"
            );
            if let Ok(mut guard) = core.lock() {
                let _ = guard.emit(CoreEvent::Toast {
                    level: hls_protocol::ToastLevel::Warning,
                    message: format!(
                        "下载已完成，但缓存未完全清理：{error}。可用“清理已完成”重试。"
                    ),
                });
            }
        }
    }
    if let Err(error) = maybe_schedule_power(core, task_id, spec) {
        let _ = writeln!(
            std::io::stderr(),
            "v7 task {task_id} was published but its completion power action failed: {error}"
        );
    }
    Ok(())
}

pub(super) fn is_link_metadata(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(super) fn cleanup_task_metadata(paths: &TaskPaths) -> Result<(), String> {
    let dir = paths.task_dir();
    // 删除前丢弃内存进度副本，任务结束注销时不能把已清理的进度文件写回来。
    crate::task_control::forget_progress_dir(&dir);
    let Some(parent) = dir.parent() else {
        return Ok(());
    };
    if !matches!(
        parent.file_name().and_then(|name| name.to_str()),
        Some(".hls-tasks")
    ) {
        return Ok(());
    }
    for name in [
        "control",
        "progress.json",
        "progress.json.tmp",
        "published.path",
        "progress.response.json",
        "native-engine.active.json.tmp",
    ] {
        remove_task_artifact(&dir.join(name))?;
    }
    match fs::remove_dir(&dir) {
        Ok(()) => {
            let _ = fs::remove_dir(parent);
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    }
    Ok(())
}

pub(super) fn remove_task_artifact(path: &Path) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    // 不遍历符号链接或 Windows junction，避免缓存路径被重定向到其他目录。
    if is_link_metadata(&metadata) {
        return Err(format!("拒绝清理重解析路径: {}", path.display()));
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
            remove_task_artifact(&entry.map_err(|error| error.to_string())?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
    .map_err(|error| format!("{}: {error}", path.display()))
}

pub(super) fn validate_owned_task_directory(paths: &TaskPaths) -> Result<(), String> {
    let dir = paths.task_dir();
    let parent = dir.parent().ok_or("任务缓存目录没有父目录")?;
    if !matches!(
        parent.file_name().and_then(|name| name.to_str()),
        Some(".hls-tasks")
    ) {
        return Err("拒绝清理非任务缓存目录".into());
    }
    for path in [parent, dir.as_path()] {
        match fs::symlink_metadata(path) {
            Ok(meta) if is_link_metadata(&meta) => {
                return Err(format!("拒绝清理重解析路径: {}", path.display()))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

pub(super) fn remove_owned_task_directory(
    paths: &TaskPaths,
    published: Option<&Path>,
) -> Result<(), String> {
    validate_owned_task_directory(paths)?;
    let dir = paths.task_dir();
    let parent = dir.parent().ok_or("任务缓存目录没有父目录")?;
    if published.is_some_and(|path| logical_canonical(path).starts_with(logical_canonical(&dir))) {
        return Err("成品位于任务缓存目录内，请先将成品移出后再删除任务".into());
    }
    crate::task_control::forget_progress_dir(&dir);
    remove_task_artifact(&dir)?;
    // 仅尝试移除空的任务容器；有其他任务时不会递归删除。
    let _ = fs::remove_dir(parent);
    Ok(())
}

pub(super) fn cleanup_completed_media(
    paths: &TaskPaths,
    published: &Path,
    keep_subtitles: bool,
) -> Result<(), String> {
    let task_dir = paths.task_dir();
    for path in [Some(task_dir.as_path()), task_dir.parent()]
        .into_iter()
        .flatten()
    {
        match fs::symlink_metadata(path) {
            Ok(meta) if is_link_metadata(&meta) => {
                return Err(format!("拒绝清理重解析路径: {}", path.display()))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
    }
    let root = logical_canonical(&task_dir);
    let published = logical_canonical(published);
    // 成品不存在时不能销毁仅存的分片；即使成品被配置在工作目录内，也必须保留。
    if !published.exists() {
        return Err("published media is missing; retaining temporary files".into());
    }
    let entries = match fs::read_dir(&task_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    // 检查点与播放字节优先级的内存副本随文件一起清理。
    crate::range_cache::forget_dir(&task_dir);
    crate::media::preview::forget_byte_priority(&task_dir);
    let mut first_error = None;
    for entry in entries {
        let result = (|| -> Result<(), String> {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // 只删媒体引擎生成的内容；保留成品定位、进度统计和未知文件。
            let temporary = matches!(
                name.as_ref(),
                "segments"
                    | "audio"
                    | "subs"
                    | "live-subtitles"
                    | "payload.downloading"
                    | "merged.mp4"
                    | "merged.mkv"
                    | "merged.ts"
                    | "merged.remux.log"
                    | "muxed.mp4"
                    | "muxed.mkv"
                    | "init.mp4"
                    | "local.m3u8"
                    | "preview.m3u8"
                    | "preview-video.m3u8"
                    | "playback-ready"
                    | "playback-priority"
                    | ".playback-priority.tmp"
                    | "playback-byte-priority"
                    | ".playback-byte-priority.tmp"
                    | "vod_segments.json"
                    | "dash_vod_segments.json"
                    | ".vod_segments.json.tmp"
                    | ".dash_vod_segments.json.tmp"
                    | "live_state.json"
                    | "live_dash_state.json"
                    | "live_subtitles.json"
                    | "audio.control"
                    | "request-body.bin"
                    | "native-engine.ranges.json"
                    | "native-engine.active.json"
                    | "native-engine.ranges.json.tmp"
                    | "native-engine.active.json.tmp"
                    | "progress.response.json"
                    | "payload.progress.json"
                    | "payload.progress.response.json"
                    | "init.progress.json"
                    | "init.progress.response.json"
                    | "sftp-resume.json"
                    | "ffmpeg-merge.log"
                    | "muxed.ffmpeg.log"
                    | "merged.ffmpeg.log"
                    | "video.part.m4s"
                    | "audio.part.m4s"
                    | "video_state"
                    | "audio_state"
                    | ".local.m3u8.tmp"
                    | ".preview.m3u8.tmp"
                    | ".preview-video.m3u8.tmp"
                    | ".live_state.json.tmp"
                    | ".live_dash_state.json.tmp"
            ) || name
                .strip_prefix("seg-")
                .and_then(|name| name.split_once('.'))
                .is_some_and(|(index, suffix)| {
                    let digits = index
                        .strip_suffix("-init")
                        .or_else(|| index.strip_suffix("-period"))
                        .unwrap_or(index);
                    !digits.is_empty()
                        && digits.bytes().all(|ch| ch.is_ascii_digit())
                        && matches!(
                            suffix,
                            "m4s" | "mp4" | "progress.json" | "progress.response.json"
                        )
                });
            if !temporary || (keep_subtitles && name == "subs") {
                return Ok(());
            }
            let path = entry.path();
            let canonical = logical_canonical(&path);
            if !canonical.starts_with(&root) {
                return Err(format!("拒绝清理任务目录外的路径: {}", path.display()));
            }
            if published.starts_with(&canonical) {
                return Ok(());
            }
            remove_task_artifact(&path)
        })();
        // 单个文件被占用时继续清理其它分片，不让一次失败保留整个视频的缓存。
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub(super) fn ensure_publish_allowed(control: &Path) -> Result<(), String> {
    match crate::task_control::read_word(control).as_str() {
        "pause" => Err("paused".into()),
        "cancel" => Err("canceled".into()),
        _ => Ok(()),
    }
}

pub(super) fn remember_published(paths: &TaskPaths, published: &Path) {
    let _ = fs::write(
        paths.task_dir().join("published.path"),
        published.to_string_lossy().as_bytes(),
    );
}

/// The finished payload recorded by `remember_published`, if it is still on disk.
/// Its presence means publication succeeded even when the completion never reached
/// the store, so startup recovery completes the task instead of downloading again.
pub(super) fn published_output_on_disk(paths: &TaskPaths) -> Option<PathBuf> {
    let text = fs::read_to_string(paths.task_dir().join("published.path")).ok()?;
    let candidate = PathBuf::from(text.trim());
    (published_path_allowed(&candidate, paths) && candidate.is_file()).then_some(candidate)
}

pub(super) fn resolved_task_output(
    core: &PersistentCore,
    task_id: &str,
    paths: &TaskPaths,
) -> PathBuf {
    resolved_snapshot_output(core.snapshot(task_id), paths)
}

pub(super) fn resolved_snapshot_output(
    task: Option<&crate::TaskSnapshot>,
    paths: &TaskPaths,
) -> PathBuf {
    // 清理线程可在快照读取期间删除 marker；一次读取失败后仍须使用已持久化的成品路径。
    let marker = fs::read_to_string(paths.task_dir().join("published.path"));
    if let Ok(text) = &marker {
        let candidate = PathBuf::from(text.trim());
        // 成品丢失时也保留原路径，不能改指向其他任务的同名文件。
        if published_path_allowed(&candidate, paths) {
            return candidate;
        }
    }
    if let Some(task) = task.filter(|task| matches!(task.status.as_str(), "completed" | "done")) {
        let saved = PathBuf::from(&task.output_path);
        if !task.output_path.is_empty() && published_path_allowed(&saved, paths) {
            return saved;
        }
    }
    if matches!(marker, Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        && paths.final_output.exists()
    {
        paths.final_output.clone()
    } else {
        paths.output.clone()
    }
}

pub(super) fn enrich_task_snapshots(
    tasks: &mut [crate::TaskSnapshot],
    specs: &HashMap<String, TaskSpec>,
) {
    for task in tasks {
        let Some(spec) = specs.get(&task.task_id) else {
            continue;
        };
        let Ok(paths) = TaskPaths::for_task(&task.task_id, spec) else {
            continue;
        };
        task.output_path = resolved_snapshot_output(Some(task), &paths)
            .to_string_lossy()
            .into_owned();
        task.playback_ready = if matches!(task.status.as_str(), "completed" | "done") {
            task.output_missing = !Path::new(&task.output_path).is_file();
            task.available_actions = crate::core_runtime::legal_actions(task);
            !task.output_missing
        } else {
            playable_task_playlist(&paths).is_some() || playable_http_total(&paths, spec).is_some()
        };
    }
}

pub(super) fn published_path_allowed(candidate: &Path, paths: &TaskPaths) -> bool {
    let canon = logical_canonical(candidate);
    let mut roots = vec![logical_canonical(&paths.task_dir())];
    if let Some(parent) = paths.final_output.parent() {
        roots.push(logical_canonical(parent));
        // 抓站同步的成品在校验后移入项目目录，仍属于该任务。
        if let Some(project) = crate::crawl::sync_project_dir(parent) {
            roots.push(logical_canonical(project));
        }
    }
    roots
        .iter()
        .any(|root| canon != *root && canon.starts_with(root))
}

pub(super) fn copy_subtitle_sidecars(task_dir: &Path, published: &Path) -> Result<(), String> {
    let subs = task_dir.join("subs");
    let entries = match fs::read_dir(subs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let stem = published
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("download");
    let parent = published.parent().unwrap_or(Path::new("."));
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "vtt" | "srt" | "ass" | "ssa" | "ttml") {
            continue;
        }
        let lang = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("und");
        if lang.contains(['/', '\\', ':']) || lang.contains("..") {
            return Err(format!("invalid subtitle filename: {}", path.display()));
        }
        let dest = parent.join(format!("{stem}.{lang}.{ext}"));
        let parent_canon = logical_canonical(parent);
        let dest_canon = logical_canonical(&dest);
        if dest_canon != parent_canon && !dest_canon.starts_with(&parent_canon) {
            return Err(format!(
                "subtitle destination escapes output directory: {}",
                dest.display()
            ));
        }
        fs::copy(&path, &dest)
            .map_err(|error| format!("copy subtitle {}: {error}", path.display()))?;
    }
    Ok(())
}
