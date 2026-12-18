//! Execution.

use super::*;

pub(super) fn current_progress(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
) -> (u64, Option<u64>) {
    core.lock()
        .ok()
        .and_then(|mut locked| {
            // 读取前先应用中继里该任务排队的周期进度，避免随后的状态变化把字节数写回旧值。
            crate::progress_relay::flush_task_locked(core, &mut locked, task_id);
            locked
                .snapshot(task_id)
                .map(|task| (task.downloaded_bytes, task.total_bytes))
        })
        .unwrap_or((0, None))
}

pub(super) fn run_task_with_progress(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
) -> Result<(), String> {
    let spec = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let net_policy = task_network_policy_context(&core, task_id, &spec)?;
    let spec = apply_site_rules_to_spec(SiteRuleStage::Worker, &core, spec)?;
    let (spec, replay_json) = hydrate_replay_headers(&core, spec)?;
    let throttle = task_throttle_context(&core, task_id, &spec)?;
    crate::net_policy::configure_throttle_context(&throttle);
    crate::net_policy::with_network_policy(Some(net_policy), || {
        crate::net_policy::with_throttle_context(Some(throttle), || {
            run_task_with_throttle(core, task_id, spec, replay_json)
        })
    })
}

pub(super) fn run_task_with_throttle(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: TaskSpec,
    replay_json: String,
) -> Result<(), String> {
    // 运行期间注册进程内控制令牌：引擎热路径不再每 50 ms 打开控制文件。
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let _control_registration = crate::task_control::register(&paths.control);
    // 运行期间登记任务路径：进度事件所需的文件事实由 worker 在取 Core 锁前采集。
    let _facts_registration = crate::progress_facts::register(
        crate::progress_facts::core_key(&core),
        task_id,
        paths.clone(),
        &spec,
    );
    // 清单任务要等合流后才能确定容器和最终扩展名。
    if matches!(
        spec.resource_kind,
        crate::ResourceKind::File | crate::ResourceKind::Ftp | crate::ResourceKind::Sftp
    ) && !spec.filename.trim().is_empty()
        && !crate::output_path::provisional_extension(&paths.final_output)
        && !spec.preserve_existing_output
        && output_policy(&core).0 == "skip"
        && paths.final_output.is_file()
    {
        return skip_existing_output(&core, task_id);
    }
    if spec.local_source_path.is_some() {
        paths.prepare()?;
        let payload = copy_local_source_payload(&core, task_id, &paths, &spec)?;
        return complete_payload(&core, task_id, &paths, &payload, &spec);
    }
    let headers: std::collections::HashMap<_, _> = spec
        .headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    match spec.resource_kind {
        crate::ResourceKind::Hls | crate::ResourceKind::Live => {
            paths.prepare()?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "parsing", "parsing")?;
            let live = matches!(spec.resource_kind, crate::ResourceKind::Live);
            let (skip_ads, download_subtitles, live_max, remux_ts_to_mp4) = {
                let guard = core
                    .lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                (
                    guard.store().setting_bool("skip_ad_segments", true)?,
                    guard.store().setting_bool("download_subtitles", true)?,
                    guard.store().setting_u64("live_record_max_minutes", 0)?,
                    guard.store().setting_bool("hls_remux_ts_to_mp4", true)?,
                )
            };
            let url = spec.url.clone();
            let proxy = spec.proxy.clone();
            let headers = headers.clone();
            let task_dir = paths
                .output
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf();
            let control = paths.control.clone();
            let progress = paths.progress.clone();
            let options = crate::media::HlsDownloadOptions {
                live,
                concurrency: spec.concurrency.max(1) as usize,
                preferred_bandwidth: spec.preferred_bandwidth,
                preferred_height: spec.preferred_height,
                preferred_variant_id: spec.preferred_variant_id.clone(),
                preferred_audio: spec.preferred_audio.clone(),
                skip_ads,
                download_subtitles,
                live_max_minutes: live_max,
                progress: Some(progress.clone()),
                remux_ts_to_mp4,
            };
            let replay_json = replay_json.clone();
            let media_core = Arc::clone(&core);
            let media_task = task_id.to_owned();
            let merged = poll_media_progress(&core, task_id, &progress, move || {
                with_replay_json(&replay_json, || {
                    crate::media::download_hls_observed(
                        &url,
                        &headers,
                        &proxy,
                        &task_dir,
                        &control,
                        options,
                        |live| {
                            let (received, total) = current_progress(&media_core, &media_task);
                            mark_progress(
                                &media_core,
                                &media_task,
                                received,
                                total,
                                "transfer",
                                if live { "recording" } else { "downloading" },
                            )
                        },
                    )
                })
            })?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "merging", "merging")?;
            complete_payload(&core, task_id, &paths, &merged, &spec)
        }
        crate::ResourceKind::Dash => {
            paths.prepare()?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "transfer", "downloading")?;
            let url = spec.url.clone();
            let proxy = spec.proxy.clone();
            let headers = headers.clone();
            let task_dir = paths
                .output
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf();
            let control = paths.control.clone();
            let progress = paths.progress.clone();
            let bandwidth = spec.preferred_bandwidth;
            let height = spec.preferred_height;
            let variant_id = spec.preferred_variant_id.clone();
            let (download_subtitles, default_concurrency, live_max_minutes) = {
                let guard = core
                    .lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                (
                    guard.store().setting_bool("download_subtitles", true)?,
                    guard.store().setting_u64("default_concurrency", 12)?,
                    guard.store().setting_u64("live_record_max_minutes", 0)?,
                )
            };
            let concurrency = if spec.concurrency > 0 {
                (spec.concurrency as usize).clamp(1, 16)
            } else {
                (default_concurrency as usize).clamp(1, 16)
            };
            let audio_name = spec.preferred_audio.clone();
            let replay_json = replay_json.clone();
            let merged = poll_media_progress(&core, task_id, &progress, move || {
                with_replay_json(&replay_json, || {
                    crate::media::download_dash_selected(
                        &url,
                        &headers,
                        &proxy,
                        &task_dir,
                        &control,
                        bandwidth,
                        height,
                        &variant_id,
                        download_subtitles,
                        &audio_name,
                        concurrency,
                        live_max_minutes,
                    )
                })
            })?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "merging", "merging")?;
            complete_payload(&core, task_id, &paths, &merged, &spec)
        }
        crate::ResourceKind::Ftp => {
            paths.prepare()?;
            let url = core
                .lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?
                .store()
                .hydrate_url(&spec.url)?;
            let output = paths.output.clone();
            let control = paths.control.clone();
            let progress = paths.output.with_extension("progress.json");
            // 任务连接数沿用 HTTP 的设置；服务器支持 REST STREAM 时分段并行，否则单连接。
            let connections =
                (spec.concurrency.max(1) as usize).min(crate::ftp_engine::MAX_FTP_CONNECTIONS);
            let proxy = spec.proxy.clone();
            let _ = poll_media_progress(&core, task_id, &progress, move || {
                crate::ftp_engine::download_ftp_routed(
                    &url,
                    &output,
                    &control,
                    true,
                    connections,
                    &proxy,
                )
                .map(|_| output.clone())
            })?;
            complete_payload(&core, task_id, &paths, &paths.output, &spec)
        }
        crate::ResourceKind::Sftp => {
            paths.prepare()?;
            let url = core
                .lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?
                .store()
                .hydrate_url(&spec.url)?;
            let output = paths.output.clone();
            let control = paths.control.clone();
            let progress = paths.output.with_extension("progress.json");
            let proxy = spec.proxy.clone();
            let _ = poll_media_progress(&core, task_id, &progress, move || {
                crate::sftp_engine::download_sftp_routed(&url, &output, &control, &proxy)
                    .map(|_| output.clone())
            })?;
            complete_payload(&core, task_id, &paths, &paths.output, &spec)
        }
        crate::ResourceKind::File => run_http_file(core, task_id, spec, replay_json),
    }
}

pub(super) fn copy_local_source_payload(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    spec: &TaskSpec,
) -> Result<PathBuf, String> {
    let source_path = spec
        .local_source_path
        .as_deref()
        .ok_or_else(|| "本地文件任务缺少源路径".to_string())?;
    let expected_size = spec
        .expected_size
        .ok_or_else(|| "本地文件任务缺少声明的文件大小".to_string())?;
    let source_path = validate_local_source_path(&spec.url, source_path, Some(expected_size))?;
    let mut source = fs::File::open(&source_path).map_err(|error| error.to_string())?;
    let initial = source.metadata().map_err(|error| error.to_string())?;
    let initial_path = fs::metadata(&source_path).map_err(|error| error.to_string())?;
    if !same_source_metadata(&initial, &initial_path) {
        return Err("本地源文件在打开时发生变化".into());
    }

    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&paths.output)
        .map_err(|error| error.to_string())?;
    let mut buffer = [0u8; 1024 * 1024];
    let mut copied = 0u64;
    loop {
        ensure_publish_allowed(&paths.control)?;
        let count = source
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        output
            .write_all(&buffer[..count])
            .map_err(|error| error.to_string())?;
        copied = copied.saturating_add(count as u64);
        // 每 MiB 一次的复制进度经中继合并，不再逐块抢 Core 锁。
        post_progress_speed(
            core,
            task_id,
            copied,
            Some(expected_size),
            0,
            "transfer",
            "downloading",
        );
    }
    ensure_publish_allowed(&paths.control)?;
    output.flush().map_err(|error| error.to_string())?;
    let final_handle = source.metadata().map_err(|error| error.to_string())?;
    let final_path = fs::metadata(&source_path).map_err(|error| error.to_string())?;
    if !same_source_metadata(&initial, &final_handle)
        || !same_source_metadata(&initial, &final_path)
    {
        return Err("本地源文件在复制期间发生变化".into());
    }
    if copied != expected_size {
        return Err(format!(
            "本地源复制大小不匹配: 声明 {expected_size} 字节，实际 {copied} 字节"
        ));
    }
    Ok(paths.output.clone())
}

pub(super) fn same_source_metadata(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.is_file()
        && right.is_file()
        && left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
        && left.created().ok() == right.created().ok()
}
