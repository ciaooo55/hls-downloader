//! Media source.

use super::*;

pub(crate) fn playable_task_playlist(paths: &TaskPaths) -> Option<PathBuf> {
    // preview 清单只在连续分片及所需音轨均就绪时发布。
    let playlist = paths.task_dir().join("preview.m3u8");
    playlist.is_file().then_some(playlist)
}

pub(crate) fn playable_http_total(paths: &TaskPaths, spec: &TaskSpec) -> Option<u64> {
    if spec.resource_kind != crate::ResourceKind::File {
        return None;
    }
    let extension = paths
        .final_output
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "mp4"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "m4v"
            | "mp3"
            | "m4a"
            | "aac"
            | "flac"
            | "ogg"
            | "opus"
            | "wav"
            | "ts"
    ) {
        return None;
    }
    let checkpoint = crate::range_cache::load_in(&paths.task_dir())?;
    let total = checkpoint.total.filter(|total| *total > 0)?;
    // 换链后工作目录不变，旧数据不能挂载为新资源。
    let key = checkpoint.resource_key.as_deref()?;
    if checkpoint.version != Some(2)
        || checkpoint.ranges.is_empty()
        || checkpoint.ranges.iter().any(|&(_, end)| end >= total)
        || spec
            .expected_size
            .is_some_and(|size| size > 0 && size != total)
        || !std::iter::once(&spec.url)
            .chain(&spec.mirrors)
            .any(|url| crate::http_engine::transfer_url_key(url) == key)
        || paths.output.metadata().ok()?.len() != total
    {
        return None;
    }
    Some(total)
}

pub(super) fn mount_task_url(
    coordinator: &CoreCoordinator,
    task_id: &str,
    server: &crate::playback::MediaServer,
) -> Result<String, String> {
    if coordinator.is_task_deleting(task_id)? {
        return Err("任务正在删除中".into());
    }
    let core = coordinator.lock()?;
    let spec = core
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let token = crate::playback::random_mount_token();
    // Serialize choosing and installing a cache mount with recording completion.
    let completed = core
        .snapshot(task_id)
        .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"));
    let url = if completed {
        let published = resolved_task_output(&core, task_id, &paths);
        if !output_available(
            &published,
            core.store().output_identity(task_id)?.as_deref(),
        ) {
            return Err("下载成品已移除或被替换".into());
        }
        server.mount(&token, published);
        server.url_for(&token)
    } else if playable_task_playlist(&paths).is_some() {
        server.mount_downloading(&token, paths.task_dir());
        format!("{}/preview.m3u8", server.url_for(&token))
    } else if let Some(total) = playable_http_total(&paths, &spec) {
        crate::media::preview::request_byte_priority(&paths.task_dir(), 0)?;
        server.mount_growing(&token, paths.task_dir(), paths.output.clone(), total);
        server.url_for(&token)
    } else {
        return Err("可播放的分片、音轨或文件字节范围尚未就绪；请稍候或等待下载完成".into());
    };
    Ok(url)
}

pub(super) fn media_token_from_url(url: &str) -> Option<String> {
    url.split("/media/")
        .nth(1)
        .map(|rest| rest.split('/').next().unwrap_or(rest).to_string())
        .filter(|token| !token.is_empty())
}
