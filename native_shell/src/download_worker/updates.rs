//! Updates.

use super::*;

pub(super) fn settings_proxy(settings: &CoreSettings, url: &str) -> String {
    crate::net_policy::effective_proxy(
        &settings.proxy_mode,
        &settings.proxy_url,
        &settings.proxy_bypass,
        url,
        "",
    )
}

pub(super) fn check_update(
    coordinator: &CoreCoordinator,
    silent: bool,
) -> Result<Vec<EventEnvelope>, String> {
    // 网络请求完成后再获取任务/数据库共享锁，避免阻塞进度写入和其他客户端。
    let event = match crate::updater::check_for_update_with_proxy(
        crate::updater::CURRENT_VERSION,
        &coordinator.transfer_proxy(&settings_proxy(
            &coordinator.settings()?,
            crate::updater::LATEST_API,
        ))?,
    ) {
        Ok(info) if info.newer => CoreEvent::UpdateAvailable {
            current: info.current,
            latest: info.latest,
            notes: info.notes,
            release_url: info.html_url,
            installer_name: info.installer_name,
            installer_size: info.installer_size,
            sha256_verified: !info.expected_sha256.is_empty(),
        },
        Ok(info) if !silent => CoreEvent::UpdateCurrent {
            current: info.current,
        },
        Ok(_) => return Ok(Vec::new()),
        Err(error) if !silent => CoreEvent::Error {
            code: "update_failed".into(),
            message: error,
        },
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "silent update check failed: {error}");
            return Ok(Vec::new());
        }
    };
    coordinator.lock()?.emit(event)
}

pub(super) fn download_update(coordinator: &CoreCoordinator) -> Result<Vec<EventEnvelope>, String> {
    let info = match crate::updater::last_update() {
        Some(info) => info,
        None => crate::updater::check_for_update_with_proxy(
            crate::updater::CURRENT_VERSION,
            &coordinator.transfer_proxy(&settings_proxy(
                &coordinator.settings()?,
                crate::updater::LATEST_API,
            ))?,
        )?,
    };
    if !info.newer {
        return coordinator.lock()?.emit(CoreEvent::UpdateCurrent {
            current: info.current,
        });
    }
    let path = crate::updater::download_installer_with_proxy(
        &info,
        &coordinator.transfer_proxy(&settings_proxy(
            &coordinator.settings()?,
            &info.installer_url,
        ))?,
    )?;
    let identity = crate::updater::verify_installer_identity(&path, &info.latest)?;
    coordinator.lock()?.emit(CoreEvent::UpdateReady {
        latest: info.latest,
        installer_path: path.display().to_string(),
        sha256: info.expected_sha256,
        product_name: identity.product_name,
        product_version: identity.product_version,
        upgrade_code: identity.upgrade_code,
    })
}

pub(super) fn install_update(
    coordinator: &CoreCoordinator,
    workbench_pid: u32,
) -> Result<Vec<EventEnvelope>, String> {
    let info = crate::updater::last_update()
        .ok_or_else(|| "没有已确认的新版本，请重新检查更新".to_string())?;
    if !info.newer {
        return Err("当前已经是最新版本".into());
    }
    let path = crate::updater::download_installer_with_proxy(
        &info,
        &coordinator.transfer_proxy(&settings_proxy(
            &coordinator.settings()?,
            &info.installer_url,
        ))?,
    )?;
    crate::updater::verify_installer_identity(&path, &info.latest)?;
    let tracked = coordinator.prepare_for_update_tracking(Duration::from_secs(15))?;
    let launch = match crate::updater::launch_update_helper(&path, &info.latest, workbench_pid) {
        Ok(launch) => launch,
        Err(error) => {
            if let Err(rollback_error) = coordinator.abort_prepared_shutdown(tracked) {
                return Err(format!(
                    "{error}; update checkpoint rollback failed: {rollback_error}"
                ));
            }
            return Err(error);
        }
    };
    coordinator.lock()?.emit(CoreEvent::UpdateInstallStarted {
        latest: info.latest,
        install_log: launch.log_path.display().to_string(),
        result_path: launch.result_path.display().to_string(),
    })
}
