//! Task actions.

use super::*;

pub(super) fn open_completed(
    coordinator: &CoreCoordinator,
    task_id: &str,
    folder: bool,
) -> Result<(), String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let published = resolved_task_output(&*coordinator.lock()?, task_id, &paths);
    let target = if folder {
        if published.is_dir() {
            published
        } else {
            published
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(published)
        }
    } else {
        published
    };
    open_path(&target)
}

pub(super) fn copy_completed_file(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let published = resolved_task_output(&*coordinator.lock()?, task_id, &paths);
    crate::write_clipboard_files(std::slice::from_ref(&published))?;
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: hls_protocol::ToastLevel::Success,
        message: format!("已复制文件 {}", published.display()),
    })
}

pub(super) fn drag_completed_file(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let published = resolved_task_output(&*coordinator.lock()?, task_id, &paths);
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
        let can_pause = coordinator
            .lock()?
            .snapshot(task_id)
            .is_some_and(|task| task.available_actions.iter().any(|item| item == "pause"));
        if can_pause {
            events.extend(coordinator.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: "pause".into(),
            })?);
        }
        coordinator.wait_for_worker_stop(task_id)?;
    }
    let current = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let mut spec = current.clone();
    if spec.resource_key.trim().is_empty() && spec.local_source_path.is_none() {
        spec.resource_key = crate::http_engine::canonical_url_key(&current.url);
    }
    drop_cross_origin_task_secrets(&mut spec, &current.url, url);
    spec.url = url.trim().to_string();
    if !cookie.trim().is_empty() {
        spec.headers.insert("Cookie".into(), cookie.trim().into());
        spec = seal_spec_secrets(coordinator, spec)?;
    }
    if let Ok(mut map) = coordinator.retries.lock() {
        map.remove(task_id);
    }
    coordinator
        .lock()?
        .replace_spec_clearing_error(task_id, spec)?;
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
