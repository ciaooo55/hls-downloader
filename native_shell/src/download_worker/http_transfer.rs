//! Http transfer.

use super::*;

pub(super) fn is_bilibili_cdn_host(url: &str) -> bool {
    let Some((_, rest)) = url.trim().split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, endpoint)| endpoint)
        .trim();
    let host = if let Some(after_bracket) = host_port.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim_end_matches('.')
    .to_ascii_lowercase();
    ["bilivideo.com", "bilivideo.cn", "hdslb.com", "bilibili.com"]
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

pub(super) fn build_audio_track_headers(
    spec: &TaskSpec,
    video_headers: &HashMap<String, String>,
    audio_url: &str,
) -> HashMap<String, String> {
    let mut headers = video_headers.clone();
    let video_origin = crate::credentials::request_origin(&spec.url);
    let audio_origin = crate::credentials::request_origin(audio_url);
    if video_origin.is_empty() || audio_origin.is_empty() || video_origin != audio_origin {
        headers.retain(|name, _| !sensitive_header_name(name));
    }
    if is_bilibili_cdn_host(audio_url)
        && !spec.source_page_url.trim().is_empty()
        && header_value_allowed("Referer", spec.source_page_url.trim())
        && !headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("referer"))
    {
        headers.insert("Referer".into(), spec.source_page_url.trim().to_string());
    }
    headers
}

pub(super) fn dual_track_part_complete(tmp_path: &Path, progress_path: &Path, url: &str) -> bool {
    use sha2::{Digest, Sha256};
    let key = Sha256::digest(crate::http_engine::transfer_url_key(url).as_bytes());
    if fs::read(progress_path.with_file_name("track.sha256"))
        .ok()
        .as_deref()
        != Some(key.as_slice())
    {
        return false;
    }
    let Some(progress) = read_progress(progress_path) else {
        return false;
    };
    progress.status == "done"
        && progress.total > 0
        && progress.downloaded == progress.total
        && fs::metadata(tmp_path)
            .map(|meta| meta.len() == progress.total)
            .unwrap_or(false)
}

pub(super) fn cleanup_dual_track_temp(
    video_tmp: &Path,
    audio_tmp: &Path,
    video_state_dir: &Path,
    audio_state_dir: &Path,
) {
    let _ = fs::remove_file(video_tmp);
    let _ = fs::remove_file(audio_tmp);
    let _ = fs::remove_dir_all(video_state_dir);
    let _ = fs::remove_dir_all(audio_state_dir);
}

pub(super) fn run_dual_track_http_file(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: TaskSpec,
    replay_json: String,
) -> Result<(), String> {
    let audio_url = spec.audio_url.trim().to_string();
    if !crate::http_engine::remote_resource_url_allowed(&audio_url)
        || !crate::http_engine::http_fetch_url_allowed(&audio_url)
    {
        return Err("音轨下载地址无效或不安全".into());
    }
    {
        let allowed_hosts = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?
            .store()
            .setting_string("allowed_hosts", "")?;
        if !crate::net_policy::url_allowed(&audio_url, &allowed_hosts) {
            return Err("音轨下载地址不在允许的域名范围内".into());
        }
    }

    let (mut base_job, paths) = build_job(task_id, &spec)?;
    base_job.replay_json = replay_json;
    let temporary_body = materialize_replay_request_body(&base_job.replay_json, &paths)?;
    if let Some(path) = &temporary_body.0 {
        base_job.body_path = path.clone();
    }
    if is_bilibili_cdn_host(&spec.url)
        && !spec.source_page_url.trim().is_empty()
        && header_value_allowed("Referer", spec.source_page_url.trim())
        && !base_job
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("referer"))
    {
        base_job
            .headers
            .insert("Referer".into(), spec.source_page_url.trim().to_string());
    }
    if let Ok(mb) = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .store()
        .setting_u64("http_chunk_size_mb", 8)
    {
        base_job.chunk_bytes = mb.clamp(1, 64) * 1024 * 1024;
    }

    let task_dir = paths.task_dir().to_path_buf();
    let video_tmp = task_dir.join("video.part.m4s");
    let audio_tmp = task_dir.join("audio.part.m4s");
    let video_state_dir = task_dir.join("video_state");
    let audio_state_dir = task_dir.join("audio_state");
    fs::create_dir_all(&video_state_dir)
        .map_err(|error| format!("create video state directory: {error}"))?;
    fs::create_dir_all(&audio_state_dir)
        .map_err(|error| format!("create audio state directory: {error}"))?;
    let video_progress = video_state_dir.join("progress.json");
    let audio_progress = audio_state_dir.join("progress.json");
    let merged_mp4 = task_dir.join("merged.mp4");

    let total_conns = base_job.connections.max(1);
    let video_conns = if total_conns <= 1 {
        1
    } else {
        (total_conns * 3).div_ceil(4).max(1)
    };
    let audio_conns = if total_conns <= 1 {
        1
    } else {
        (total_conns / 4).max(1)
    };

    let sibling_abort = Arc::new(AtomicBool::new(false));
    let mut video_job = base_job.clone();
    video_job.output = video_tmp.clone();
    video_job.progress = video_progress.clone();
    video_job.total = 0;
    video_job.connections = video_conns;
    video_job.range_stop = Some(Arc::clone(&sibling_abort));

    let audio_headers = build_audio_track_headers(&spec, &video_job.headers, &audio_url);
    let audio_job = crate::http_engine::Job {
        url: audio_url.clone(),
        headers: audio_headers,
        output: audio_tmp.clone(),
        connections: audio_conns,
        chunk_bytes: video_job.chunk_bytes,
        total: 0,
        sequential: false,
        resume_from: 0,
        proxy: video_job.proxy.clone(),
        resource_key: crate::http_engine::transfer_url_key(&audio_url),
        etag: String::new(),
        last_modified: String::new(),
        control: paths.control.clone(),
        progress: audio_progress.clone(),
        method: "GET".into(),
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: video_job.replay_json.clone(),
        curl_body_limit: None,
        range_stop: Some(Arc::clone(&sibling_abort)),
        installer_download: false,
        origin_boundary: spec.origin_boundary.clone(),
    };

    #[derive(Clone, Copy)]
    enum DualTrackKind {
        Video,
        Audio,
    }

    let (sender, receiver) = mpsc::channel();
    let (initial_bytes, _) = current_progress(&core, task_id);
    let mut rate = crate::http_engine::TransferRate::new(initial_bytes);
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();

    let mut video_finished = dual_track_part_complete(&video_tmp, &video_progress, &video_job.url);
    let mut audio_finished = dual_track_part_complete(&audio_tmp, &audio_progress, &audio_job.url);
    for (job, finished) in [(&video_job, video_finished), (&audio_job, audio_finished)] {
        if !finished {
            use sha2::{Digest, Sha256};
            // 先清除旧完成标记，避免进程在新请求开始前退出后误认旧文件。
            match fs::remove_file(&job.progress) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => {}
            }
            fs::write(
                job.progress.with_file_name("track.sha256"),
                Sha256::digest(job.resource_key.as_bytes()),
            )
            .map_err(|error| error.to_string())?;
        }
    }
    let mut video_mirrors = Vec::new();

    let video_worker = (!video_finished).then(|| {
        let video_sender = sender.clone();
        let video_throttle = throttle.clone();
        let video_policy = net_policy.clone();
        thread::spawn(move || {
            let res = crate::net_policy::with_network_policy(video_policy, || {
                crate::net_policy::with_throttle_context(video_throttle, || {
                    run_job_report(&video_job)
                })
            });
            let _ = video_sender.send((DualTrackKind::Video, res));
        })
    });

    let audio_worker = (!audio_finished).then(|| {
        let audio_sender = sender.clone();
        thread::spawn(move || {
            let res = crate::net_policy::with_network_policy(net_policy, || {
                crate::net_policy::with_throttle_context(throttle, || run_job_report(&audio_job))
            });
            let _ = audio_sender.send((DualTrackKind::Audio, res));
        })
    });
    drop(sender);

    let download_result: Result<(), String> = (|| {
        while !video_finished || !audio_finished {
            match receiver.recv_timeout(Duration::from_millis(200)) {
                Ok((kind, outcome)) => {
                    let report = outcome.map_err(|error| match error {
                        crate::http_engine::EngineError::RangeUnsupported(message)
                            if !message.starts_with("resource identity changed:") =>
                        {
                            format!("range response rejected: {message}")
                        }
                        error => error.to_string(),
                    })?;
                    match kind {
                        DualTrackKind::Video => {
                            video_finished = true;
                            video_mirrors = report.mirrors;
                        }
                        DualTrackKind::Audio => {
                            audio_finished = true;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let vp = read_progress(&video_progress);
                    let ap = read_progress(&audio_progress);
                    let v_done = if video_finished {
                        fs::metadata(&video_tmp).map(|m| m.len()).unwrap_or(0)
                    } else {
                        vp.as_ref().map_or(0, |p| p.downloaded)
                    };
                    let a_done = if audio_finished {
                        fs::metadata(&audio_tmp).map(|m| m.len()).unwrap_or(0)
                    } else {
                        ap.as_ref().map_or(0, |p| p.downloaded)
                    };
                    let v_total = if video_finished {
                        v_done
                    } else {
                        vp.as_ref().map_or(0, |p| p.total)
                    };
                    let a_total = if audio_finished {
                        a_done
                    } else {
                        ap.as_ref().map_or(0, |p| p.total)
                    };
                    let downloaded = v_done.saturating_add(a_done);
                    let total =
                        (v_total > 0 && a_total > 0).then(|| v_total.saturating_add(a_total));
                    post_progress_speed(
                        &core,
                        task_id,
                        downloaded,
                        total,
                        rate.sample(downloaded),
                        "transfer",
                        "downloading",
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("dual-track HTTP worker disconnected".into());
                }
            }
        }
        Ok(())
    })();

    let user_canceled_before_join = matches!(
        crate::http_engine::read_control(&paths.control),
        crate::http_engine::Control::Cancel
    );
    if download_result.is_err() {
        // Interrupt the sibling worker via the private `sibling_abort` flag without
        // polluting `paths.control` with `"cancel"`, preserving completed/partial
        // track payloads and checkpoints for URL refresh or retry.
        sibling_abort.store(true, Ordering::SeqCst);
    }
    let video_joined = video_worker.map(thread::JoinHandle::join);
    let audio_joined = audio_worker.map(thread::JoinHandle::join);

    if let Err(error) = download_result {
        let control_after_join = crate::http_engine::read_control(&paths.control);
        let user_canceled = user_canceled_before_join
            || matches!(control_after_join, crate::http_engine::Control::Cancel);
        if user_canceled {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
            return Err("canceled".into());
        }
        if matches!(control_after_join, crate::http_engine::Control::Pause) || error == "paused" {
            return Err("paused".into());
        }
        return Err(error);
    }
    if let Some(joined) = video_joined {
        joined.map_err(|_| "dual-track video HTTP worker panicked".to_string())?;
    }
    if let Some(joined) = audio_joined {
        joined.map_err(|_| "dual-track audio HTTP worker panicked".to_string())?;
    }

    if !video_mirrors.is_empty() {
        core.lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?
            .set_mirror_result(
                task_id,
                video_mirrors
                    .into_iter()
                    .map(|item| MirrorStatus {
                        url: item.url,
                        final_url: item.final_url,
                        state: item.state,
                        detail: item.detail,
                        ranges: item.ranges,
                    })
                    .collect(),
            )?;
    }

    if let Err(error) = ensure_publish_allowed(&paths.control) {
        if error == "canceled" {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
        }
        return Err(error);
    }

    let combined_bytes = fs::metadata(&video_tmp)
        .map(|meta| meta.len())
        .unwrap_or(0)
        .saturating_add(fs::metadata(&audio_tmp).map(|meta| meta.len()).unwrap_or(0));
    mark_progress(
        &core,
        task_id,
        combined_bytes,
        (combined_bytes > 0).then_some(combined_bytes),
        "merging",
        "merging",
    )?;

    if let Err(error) = crate::media::mux_av_with_offset(
        &video_tmp,
        Some(&audio_tmp),
        &[],
        &merged_mp4,
        &paths.control,
        0.0,
    ) {
        let control_after_mux = crate::http_engine::read_control(&paths.control);
        if matches!(control_after_mux, crate::http_engine::Control::Cancel) {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
            return Err("canceled".into());
        }
        if matches!(control_after_mux, crate::http_engine::Control::Pause) || error == "paused" {
            let _ = fs::remove_file(&merged_mp4);
            return Err("paused".into());
        }
        return Err(error);
    }

    let mut publish_spec = spec;
    publish_spec.expected_size = None;
    let publish_res = complete_payload(&core, task_id, &paths, &merged_mp4, &publish_spec);
    // 同名跳过也返回 Ok。成功后的缓存清理由成品记录持久化流程统一处理。
    if publish_res.is_err()
        && matches!(
            crate::http_engine::read_control(&paths.control),
            crate::http_engine::Control::Cancel
        )
    {
        cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
        let _ = fs::remove_file(&merged_mp4);
    }
    publish_res
}

pub(super) fn run_http_file(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: TaskSpec,
    replay_json: String,
) -> Result<(), String> {
    if !spec.audio_url.trim().is_empty() {
        return run_dual_track_http_file(core, task_id, spec, replay_json);
    }
    let (mut job, mut paths) = build_job(task_id, &spec)?;
    // A disconnected open FLV has no resumable identity. Preserve any recorded
    // media prefix on retry or recovery instead of opening the same path for truncation.
    if paths.output.is_file()
        && read_progress(&paths.progress)
            .is_some_and(|p| matches!(p.status.as_str(), "recording" | "recorded"))
    {
        match crate::http_engine::finish_flv_file(&paths.output) {
            Ok(_) => return complete_payload(&core, task_id, &paths, &paths.output, &spec),
            Err(crate::http_engine::EngineError::Failed(message))
                if message == crate::http_engine::FLV_NO_COMPLETE_MEDIA_TAGS
                    && crate::task_control::read_word(&paths.control) != "finish" =>
            {
                // Disconnected after header/metadata before any complete A/V tag arrived;
                // allow retry to reconnect cleanly instead of failing permanently.
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    job.replay_json = replay_json;
    let temporary_body = materialize_replay_request_body(&job.replay_json, &paths)?;
    if let Some(path) = &temporary_body.0 {
        job.body_path = path.clone();
    }
    if let Ok(mb) = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .store()
        .setting_u64("http_chunk_size_mb", 8)
    {
        job.chunk_bytes = mb.clamp(1, 64) * 1024 * 1024;
    }
    let (sender, receiver) = mpsc::channel();
    let (initial_bytes, _) = current_progress(&core, task_id);
    let mut rate = crate::http_engine::TransferRate::new(initial_bytes);
    let worker_abort = Arc::new(AtomicBool::new(false));
    let mut worker_job = job.clone();
    worker_job.range_stop = Some(Arc::clone(&worker_abort));
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();
    let allow_stream_recording =
        spec.expected_size.is_none() && spec.checksum.is_none() && spec.mirrors.is_empty();
    let max_minutes = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned")?
        .store()
        .setting_u64("live_record_max_minutes", 0)?;
    let mut recording_start = None;
    let worker = thread::spawn(move || {
        let result = crate::net_policy::with_network_policy(net_policy, || {
            crate::net_policy::with_throttle_context(throttle, || {
                crate::http_engine::run_file_job_report(&worker_job, allow_stream_recording)
            })
        });
        let _ = sender.send(result);
    });
    let mut worker_finished = false;
    let result = (|| loop {
        let result = receiver.recv_timeout(Duration::from_millis(200));
        if spec.filename.trim().is_empty() {
            if let Some(filename) = http_response_filename(&paths) {
                paths.final_output = paths.final_output.with_file_name(&filename);
                core.lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?
                    .set_task_filename(task_id, filename)?;
            }
        }
        match result {
            Ok(result) => {
                worker_finished = true;
                let report = result.map_err(|error| match error {
                    crate::http_engine::EngineError::RangeUnsupported(message)
                        if !message.starts_with("resource identity changed:") =>
                    {
                        format!("range response rejected: {message}")
                    }
                    error => error.to_string(),
                })?;
                if !report.mirrors.is_empty() {
                    core.lock()
                        .map_err(|_| "v7 Core mutex poisoned".to_string())?
                        .set_mirror_result(
                            task_id,
                            report
                                .mirrors
                                .into_iter()
                                .map(|item| MirrorStatus {
                                    url: item.url,
                                    final_url: item.final_url,
                                    state: item.state,
                                    detail: item.detail,
                                    ranges: item.ranges,
                                })
                                .collect(),
                        )?;
                }
                return complete_payload(&core, task_id, &paths, &paths.output, &spec);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(progress) = read_progress(&paths.progress) {
                    let recording = progress.status == "recording";
                    if recording
                        && max_minutes > 0
                        && recording_start
                            .get_or_insert_with(Instant::now)
                            .elapsed()
                            .as_secs()
                            >= max_minutes.saturating_mul(60)
                    {
                        let _core = core.lock().map_err(|_| "v7 Core mutex poisoned")?;
                        if crate::task_control::read_word(&paths.control) == "run" {
                            paths.set_control("finish")?;
                        }
                    }
                    if recording && crate::task_control::read_word(&paths.control) == "finish" {
                        worker_abort.store(true, Ordering::SeqCst);
                    }
                    post_progress_speed(
                        &core,
                        task_id,
                        progress.downloaded,
                        (progress.total > 0).then_some(progress.total),
                        rate.sample(progress.downloaded),
                        "transfer",
                        if recording {
                            "recording"
                        } else {
                            "downloading"
                        },
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("download HTTP worker disconnected".into())
            }
        }
    })();
    if !worker_finished && result.is_err() {
        // Abort the child HTTP worker (both multi-range and single-stream) while
        // recording that `"cancel"` came from internal failure teardown so `spawn()`
        // still classifies the outcome as `"failed"` rather than user-canceled.
        worker_abort.store(true, Ordering::SeqCst);
        if matches!(
            crate::http_engine::read_control(&paths.control),
            crate::http_engine::Control::Run
        ) {
            mark_internal_teardown_control(&paths.control);
            let _ = paths.set_control("cancel");
        }
    }
    let joined = worker.join();
    match (result, joined) {
        (Ok(()), Ok(())) => Ok(()),
        (_, Err(_)) => Err("download HTTP worker panicked".into()),
        (Err(error), Ok(())) => Err(error),
    }
}

pub(super) fn http_response_filename(paths: &TaskPaths) -> Option<String> {
    let metadata: Value =
        serde_json::from_slice(&fs::read(paths.progress.with_extension("response.json")).ok()?)
            .ok()?;
    let filename =
        crate::output_path::disposition_filename(metadata.get("content_disposition")?.as_str()?);
    (!filename.is_empty()).then_some(filename)
}
