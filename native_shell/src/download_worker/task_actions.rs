//! Task actions.

use super::*;

pub(super) fn completed_output(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<PathBuf, String> {
    let (task, spec, identity) = {
        let core = coordinator.lock()?;
        let task = core
            .snapshot(task_id)
            .filter(|task| matches!(task.status.as_str(), "completed" | "done"))
            .ok_or("任务尚未完成或已移除")?;
        let spec = core.task_spec(task_id).cloned().ok_or("任务已移除")?;
        (task.clone(), spec, core.store().output_identity(task_id)?)
    };
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let output = resolved_snapshot_output(Some(&task), &paths);
    if !output_available(&output, identity.as_deref()) {
        return Err("下载成品已移除或被替换".into());
    }
    Ok(output)
}

pub(super) fn open_completed(
    coordinator: &CoreCoordinator,
    task_id: &str,
    folder: bool,
) -> Result<(), String> {
    let published = completed_output(coordinator, task_id)?;
    let target = if folder {
        published.parent().ok_or("找不到成品所在目录")?
    } else {
        &published
    };
    open_path(target)
}

pub(super) fn completed_outputs(
    coordinator: &CoreCoordinator,
    task_ids: &[String],
) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for id in task_ids {
        let path = completed_output(coordinator, id)?;
        if !path.is_absolute() {
            return Err("文件路径尚未就绪，请刷新任务".into());
        }
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Err("请选择已下载的文件".into());
    }
    Ok(paths)
}

pub(super) fn copy_completed_files(
    coordinator: &CoreCoordinator,
    task_ids: &[String],
) -> Result<Vec<EventEnvelope>, String> {
    let paths = completed_outputs(coordinator, task_ids)?;
    crate::write_clipboard_files(&paths)?;
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Success,
        message: format!("已复制 {} 个文件，可粘贴到目标文件夹", paths.len()),
    })
}

pub(super) fn drag_completed_file(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let published = completed_output(coordinator, task_id)?;
    if crate::completed_file_drag(&published)? == hls_client::file_transfer::DragOutcome::Canceled {
        return Ok(Vec::new());
    }
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Info,
        message: format!("可拖到资源管理器 {}", published.display()),
    })
}

pub(super) fn set_task_speed(
    coordinator: &CoreCoordinator,
    task_id: &str,
    kib: u32,
) -> Result<Vec<EventEnvelope>, String> {
    let mut spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    spec.speed_limit_kib = kib;
    coordinator.lock()?.replace_spec(task_id, spec)?;
    crate::net_policy::configure_scoped_limit(&format!("task:{task_id}"), u64::from(kib));
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Success,
        message: if kib == 0 {
            "已取消任务限速".into()
        } else {
            format!("任务限速 {kib} KiB/s")
        },
    })
}

pub(super) fn refreshed_task_url(current: &TaskSpec, url: &str) -> TaskSpec {
    let mut spec = current.clone();
    let url = url.trim();
    drop_cross_origin_task_secrets(&mut spec, &current.url, url);
    spec.url = url.to_string();
    if spec.local_source_path.is_none() {
        // 同站同名只用于匹配浏览器任务。复用断点还要求去掉签名后的资源地址一致。
        if crate::http_engine::transfer_url_key(url)
            != crate::http_engine::transfer_url_key(&current.url)
        {
            spec.etag.clear();
            spec.last_modified.clear();
        }
        spec.resource_key = crate::http_engine::canonical_url_key(url);
    }
    spec
}

pub(super) fn refresh_task_request(
    coordinator: &CoreCoordinator,
    task_id: &str,
    url: &str,
    cookie: &str,
    auto_resume: bool,
) -> Result<Vec<EventEnvelope>, String> {
    reject_task_url(url)?;
    let settings = coordinator.settings()?;
    if !crate::net_policy::url_allowed(url, &settings.allowed_hosts) {
        return Err("地址不在允许的域名白名单中".into());
    }
    if cookie.len() > 16 * 1024 || cookie.contains(['\r', '\n', '\0']) {
        return Err("Cookie 格式无效或长度超过 16 KiB".into());
    }
    if coordinator.lock()?.task_spec(task_id).is_none() {
        return Err(format!("unknown task {task_id}"));
    }
    let mut events = Vec::new();
    if coordinator.worker_is_active(task_id)? {
        let (can_pause, is_terminal) = coordinator
            .lock()?
            .snapshot(task_id)
            .map(|task| {
                let can_pause = task.available_actions.iter().any(|item| item == "pause");
                let is_terminal = matches!(
                    task.status.as_str(),
                    "completed" | "done" | "failed" | "canceled" | "cancelled"
                );
                (can_pause, is_terminal)
            })
            .unwrap_or((false, false));
        if can_pause {
            events.extend(coordinator.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: "pause".into(),
            })?);
            coordinator.wait_for_worker_stop(task_id)?;
        } else if is_terminal {
            coordinator.wait_for_worker_stop(task_id)?;
        } else {
            return Err("当前任务正在录制直播且不支持暂停，请先停止录制后再更新地址".into());
        }
    }
    let current = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let mut spec = refreshed_task_url(&current, url);
    if !cookie.trim().is_empty() {
        spec.headers.insert("Cookie".into(), cookie.trim().into());
        spec = seal_spec_secrets(coordinator, spec)?;
    }
    if let Ok(mut map) = coordinator.retries.lock() {
        map.remove(task_id);
    }
    {
        let mut core = coordinator.lock()?;
        core.replace_spec_clearing_error(task_id, spec)?;
        // 手动换链成功后，同名的下一次浏览器下载应进入正常接管流程。
        coordinator.clear_armed_refresh_for_task(task_id);
    }
    events.extend(coordinator.lock()?.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Success,
        message: if cookie.trim().is_empty() {
            "已更新下载地址".into()
        } else {
            "已更新下载地址和站点凭据".into()
        },
    })?);
    if auto_resume {
        events.extend(coordinator.auto_resume_refreshed_task(task_id)?);
    }
    Ok(events)
}

pub(super) fn open_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("打开目标为空".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if path.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err("打开目标包含无效空字符".into());
        }
        let file: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        // SAFETY: Both `operation` and `file` are NUL-terminated UTF-16 buffers without
        // interior NULs that outlive `ShellExecuteW`, and optional parameter/directory
        // pointers are null.
        let result = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            )
        };
        if result as isize <= 32 {
            return Err(format!("打开文件失败 ({})", result as isize));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if path.to_string_lossy().contains('\0') {
            return Err("打开目标包含无效空字符".into());
        }
        Err("当前系统不支持打开文件".into())
    }
}
