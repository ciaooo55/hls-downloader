//! Progress.

use super::*;

pub(super) fn task_failure_from_error(
    error: &str,
    stage: &str,
    url: &str,
    attempt: u32,
    has_credential_ref: bool,
) -> crate::TaskFailure {
    let lower = error.to_ascii_lowercase();
    let http_status = extract_http_status(error);
    let (code, hint) = if error == super::worker::WORKER_PANIC_ERROR {
        (
            "WORKER_PANIC".into(),
            "下载线程异常退出，请手动重试；若重复出现，请保留诊断日志".into(),
        )
    } else if lower.starts_with("av_scan_error:") {
        (
            "AV_SCAN_FAILED".into(),
            "安全扫描未能完成，文件未发布；请检查扫描器配置后重试".into(),
        )
    } else if lower.starts_with("av_threat:") {
        (
            "AV_THREAT".into(),
            "安全扫描发现风险，文件不会发布到最终目录".into(),
        )
    } else if lower.starts_with("range response rejected:") {
        (
            "RANGE_UNSUPPORTED".into(),
            "服务器未按请求返回有效的分段数据，无法安全续传。已下载的缓存会保留；请回到来源页面重新获取地址并新建任务，不要反复重试原任务".into(),
        )
    } else if let Some(status) = http_status {
        let hint = match status {
            401 if !has_credential_ref => "服务器要求登录：手工新建任务请在“请求”页填写 Cookie 或 Authorization 请求头；也可从已登录页面通过浏览器插件重新发送",
            401 => "服务器拒绝了当前凭据，请回到原网页刷新登录状态后重新发送，或更新任务的请求头/Cookie",
            403 => "访问凭据或短效签名可能已过期，请回到原网页刷新后重新发送资源",
            404 => "资源地址已失效或文件已被移动，请回到来源页面重新识别",
            408 | 425 | 429 => "服务器暂时限制请求，请降低并发并稍后重试",
            500..=599 => "服务器暂时不可用，请稍后重试或切换备用地址",
            _ => "服务器拒绝了下载请求，请检查资源地址和站点规则",
        };
        (format!("HTTP_{status}"), hint.to_string())
    } else if lower.starts_with("resource identity changed:") {
        (
            "RESOURCE_CHANGED".into(),
            "服务端文件内容已变化，已保存的片段不会与新内容拼接。请新建任务下载当前文件，原任务缓存已保留".into(),
        )
    } else if is_missing_ffmpeg_error(&lower) {
        (
            "MEDIA_MERGE_FAILED".into(),
            "未找到可用的 FFmpeg 可执行文件，请在设置中配置正确的 FFmpeg 路径后重试".into(),
        )
    } else if lower.starts_with("ffmpeg ") || lower.contains("local playlist missing for ffmpeg") {
        (
            "MEDIA_MERGE_FAILED".into(),
            "分片已保留，请查看合流日志；修正问题后重试可复用已下载的分片".into(),
        )
    } else if is_size_disagreement(&lower) {
        (
            "SIZE_MISMATCH".into(),
            "服务端文件内容已变化，请重新识别后再下载".into(),
        )
    } else if lower.contains("checksum") || lower.contains("校验") {
        (
            "CHECKSUM_FAILED".into(),
            "文件校验未通过，请重新下载或确认发布方提供的校验值".into(),
        )
    } else if lower.contains("av_threat") || lower.contains("virus") || lower.contains("病毒") {
        (
            "AV_THREAT".into(),
            "安全扫描发现风险，文件不会发布到最终目录".into(),
        )
    } else if lower.contains("no space")
        || lower.contains("disk full")
        || lower.contains("磁盘空间")
    {
        (
            "DISK_FULL".into(),
            "清理保存盘空间或更换下载目录后重试".into(),
        )
    } else if lower.contains("access denied")
        || lower.contains("permission denied")
        || lower.contains("拒绝访问")
    {
        (
            "OUTPUT_PERMISSION".into(),
            "更换到当前用户可写的下载目录后重试".into(),
        )
    } else if lower.contains("timed out") || lower.contains("timeout") || lower.contains("超时") {
        (
            "NETWORK_TIMEOUT".into(),
            "检查网络或代理设置，降低并发后重试".into(),
        )
    } else if is_drm_protection_error(&lower, error) {
        (
            "DRM_PROTECTED".into(),
            "该流媒体受 DRM 加密保护，当前不支持直接解密下载".into(),
        )
    } else if is_network_policy_error(&lower, error) {
        (
            "NETWORK_POLICY".into(),
            "当前网络策略、域名白名单或代理配置拒绝了该请求，请检查设置后重试".into(),
        )
    } else if lower.contains("invalid url")
        || lower.contains("invalid uri")
        || lower.contains("地址无效")
    {
        (
            "INVALID_URL".into(),
            "检查下载地址格式，或回到来源页面重新识别".into(),
        )
    } else {
        (
            "DOWNLOAD_FAILED".into(),
            "查看任务日志确认失败位置，修正网络或站点设置后重试".into(),
        )
    };
    crate::TaskFailure {
        code,
        message: error.trim().chars().take(800).collect(),
        stage: stage.to_string(),
        url: url.to_string(),
        hint,
        http_status,
        attempt,
    }
}

pub(super) fn is_drm_protection_error(lower: &str, raw: &str) -> bool {
    lower.contains("drm")
        || lower.contains("widevine")
        || lower.contains("playready")
        || lower.contains("fairplay")
        || lower.contains("clearkey")
        || lower.contains("wiseplay")
        || lower.contains("sample-aes")
        || lower.contains("keyformat")
        || raw.contains("加密保护")
        || raw.contains("不支持的 HLS 加密")
}

pub(super) fn is_missing_ffmpeg_error(lower: &str) -> bool {
    lower.contains("ffmpeg not found")
        || lower.contains("missing ffmpeg")
        || lower.contains("ffmpeg 可执行文件")
}

pub(super) fn is_network_policy_error(lower: &str, raw: &str) -> bool {
    raw.contains("允许的域名")
        || raw.contains("白名单")
        || raw.contains("未配置代理")
        || raw.contains("不支持的代理协议")
        || raw.contains("不支持 HTTPS 系统代理")
        || raw.contains("不支持的系统代理协议")
        || raw.contains("尚不支持到 HTTPS 代理")
        || raw.contains("代理地址无效")
        || raw.contains("代理主机无效")
        || raw.contains("代理认证失败")
        || raw.contains("拒绝认证方式")
        || raw.contains("系统代理解析失败")
        || lower.contains("allowed_hosts")
        || lower.contains("private network")
        || lower.contains("permitted network")
        || lower.contains("punycode")
        || lower.contains("disallowed")
        || lower.contains("local host")
        || lower.contains("not configured")
        || lower.contains("invalid winhttp proxy")
        || lower.contains("invalid proxy")
        || lower.contains("unsupported proxy")
        || lower.contains("url must be http")
}

pub(super) fn is_auto_retryable_task_failure(failure_code: &str, error: &str) -> bool {
    let code_upper = failure_code.trim().to_ascii_uppercase();
    if matches!(
        code_upper.as_str(),
        "WORKER_PANIC"
            | "DISK_FULL"
            | "OUTPUT_PERMISSION"
            | "RANGE_UNSUPPORTED"
            | "RESOURCE_CHANGED"
            | "MEDIA_MERGE_FAILED"
            | "FFMPEG_MISSING"
            | "AV_THREAT"
            | "AV_SCAN_FAILED"
            | "INVALID_URL"
            | "DRM_PROTECTED"
            | "NETWORK_POLICY"
            | "POLICY_BLOCKED"
    ) {
        return false;
    }
    if let Some(raw_status) = code_upper.strip_prefix("HTTP_") {
        if let Ok(status) = raw_status.parse::<u16>() {
            if !crate::http_engine::retryable_http_status(status) {
                return false;
            }
        }
    }
    let lower = error.to_ascii_lowercase();
    if lower.starts_with("av_scan_error:")
        || lower.starts_with("resource identity changed:")
        || lower.starts_with("range response rejected:")
        || lower.starts_with("ffmpeg ")
        || lower.contains("local playlist missing for ffmpeg")
        || is_drm_protection_error(&lower, error)
        || is_missing_ffmpeg_error(&lower)
        || is_network_policy_error(&lower, error)
    {
        return false;
    }
    extract_http_status(error).is_none_or(crate::http_engine::retryable_http_status)
}

/// Every transport words a size disagreement differently, so the classifier has
/// to recognise all of them.  Matching only the literal "size mismatch" silently
/// dropped HTTP body/range, SFTP and web-seed failures into the generic hint,
/// which told the user to re-check the URL instead of telling them the resource
/// itself had changed.
pub(super) fn is_size_disagreement(lower: &str) -> bool {
    lower.contains("size mismatch")
        || lower.contains("length mismatch")
        || lower.contains("大小不匹配")
        || lower.contains("长度不匹配")
}
pub(super) fn failure_stage(current: &str, error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.starts_with("av_scan_error:") || lower.starts_with("av_threat:") {
        "av_scan".into()
    } else if lower.starts_with("ffmpeg ")
        || is_missing_ffmpeg_error(&lower)
        || lower.contains("local playlist missing for ffmpeg")
    {
        "merging".into()
    } else if lower.contains("checksum") || lower.contains("校验") {
        "checksum".into()
    } else if is_size_disagreement(&lower) {
        "size".into()
    } else if lower.contains("av_threat") || lower.contains("virus") || lower.contains("病毒") {
        "av_scan".into()
    } else if current.trim().is_empty() || current == "finished" {
        "transfer".into()
    } else {
        current.to_string()
    }
}

pub(super) fn mark_progress(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    downloaded: u64,
    total: Option<u64>,
    stage: &str,
    status: &str,
) -> Result<(), String> {
    mark_progress_speed(core, task_id, downloaded, total, 0, stage, status)
}

pub(super) fn mark_progress_speed(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    downloaded: u64,
    total: Option<u64>,
    speed_bytes_per_sec: u64,
    stage: &str,
    status: &str,
) -> Result<(), String> {
    // 文件事实在取锁前采集，锁内的 progress_event 只读内存。
    crate::progress_facts::refresh(crate::progress_facts::core_key(core), task_id);
    let mut guard = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    // 同步状态变化前先应用中继里排队的周期进度（同一把 Core 锁内），事件顺序与逐次同步写一致；
    // 已持锁，顺带应用其他任务的排队样本。
    crate::progress_relay::flush_task_locked(core, &mut guard, task_id);
    crate::progress_relay::drain_locked(core, &mut guard);
    guard.handle(CoreCommand::UpdateProgress {
        task_id: task_id.into(),
        downloaded_bytes: downloaded,
        total_bytes: total,
        speed_bytes_per_sec,
        stage: stage.into(),
        status: status.into(),
    })?;
    Ok(())
}

/// 周期进度：交给进度中继合并，worker 线程不阻塞等待全局 Core 锁（见 `progress_relay`）。
pub(super) fn post_progress_speed(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    downloaded: u64,
    total: Option<u64>,
    speed_bytes_per_sec: u64,
    stage: &str,
    status: &str,
) {
    crate::progress_facts::refresh(crate::progress_facts::core_key(core), task_id);
    crate::progress_relay::post(
        core,
        task_id,
        crate::progress_relay::ProgressSample {
            downloaded,
            total,
            speed: speed_bytes_per_sec,
            stage: stage.into(),
            status: status.into(),
        },
    );
}

pub(super) fn poll_media_progress<T, F>(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    progress: &Path,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();
    thread::spawn(move || {
        let result = crate::net_policy::with_network_policy(net_policy, || {
            crate::net_policy::with_throttle_context(throttle, work)
        });
        let _ = sender.send(result);
    });
    let initial_bytes = core
        .lock()
        .ok()
        .and_then(|core| core.snapshot(task_id).map(|task| task.downloaded_bytes))
        .unwrap_or(0);
    let mut rate = crate::http_engine::TransferRate::new(initial_bytes);
    let mut last_downloaded = initial_bytes;
    loop {
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(item) = read_progress(progress) {
                    // 恢复时先枚举视频缓存再枚举音轨缓存，不能把未枚举完整的前缀当成进度倒退。
                    if item.downloaded < last_downloaded && item.status != "recording" {
                        continue;
                    }
                    last_downloaded = last_downloaded.max(item.downloaded);
                    let merging = item.status == "merging";
                    let speed = if merging {
                        0
                    } else {
                        rate.sample(last_downloaded)
                    };
                    post_progress_speed(
                        core,
                        task_id,
                        last_downloaded,
                        (item.total > 0).then_some(item.total),
                        speed,
                        if merging { "merging" } else { "transfer" },
                        if merging {
                            "merging"
                        } else if item.status == "recording" {
                            "recording"
                        } else {
                            "downloading"
                        },
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("v7 media worker disconnected".into());
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Progress {
    pub(super) downloaded: u64,
    pub(super) total: u64,
    pub(super) status: String,
}

pub(super) fn read_progress(path: &Path) -> Option<Progress> {
    let value: Value =
        serde_json::from_str(&crate::task_control::read_progress_file(path)?).ok()?;
    Some(Progress {
        downloaded: value.get("downloaded")?.as_u64()?,
        total: value.get("total").and_then(Value::as_u64).unwrap_or(0),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}
