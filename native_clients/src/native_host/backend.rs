//! Native Host 对外部的全部依赖：Core 连接，以及桌面工作台和 Presenter 的启动。

use super::*;

pub(super) trait HostBackend {
    fn handle(&mut self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String>;

    /// 在写入凭据或拉起界面之前确认 Core 连接仍然有效。
    fn confirm_live(&mut self) -> Result<(), String>;

    fn events_after(&mut self, after: u64, wait_ms: u64) -> Result<hls_client::EventBatch, String>;

    fn admit_handoff(&mut self, handoff_json: &str) -> Result<crate::CorePipeResponse, String>;

    #[cfg(test)]
    fn snapshot_tasks(&mut self) -> Result<Vec<TaskSnapshot>, String>;

    fn get_task(&mut self, task_id: &str) -> Result<Option<TaskSnapshot>, String> {
        for envelope in self.handle(CoreCommand::GetTask {
            task_id: task_id.to_string(),
        })? {
            match envelope.event {
                CoreEvent::TaskUpdated { snapshot } => return Ok(Some(snapshot)),
                CoreEvent::Error { code, .. } if code == "task_not_found" => return Ok(None),
                CoreEvent::Error { message, .. } => return Err(message),
                _ => {}
            }
        }
        Err("下载引擎未返回任务状态".into())
    }

    fn popup_settings(&mut self) -> Result<PopupSettingsSnapshot, String>;

    fn store_settings(
        &mut self,
        values: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), String>;

    fn store_credential(
        &mut self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String>;

    fn delete_credential(&mut self, credential_ref: &str) -> Result<(), String>;

    fn query_handoffs(
        &mut self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String>;

    fn subtitle(&mut self, request: Value) -> Result<Value, String>;

    /// 启动桌面工作台进程。带 `launch_id` 的启动必须能找到安装目录。
    fn launch_workbench(&mut self, launch_id: Option<&str>) -> Result<(), String>;

    fn open_workbench(&mut self) -> Result<(), String> {
        self.handle(CoreCommand::OpenMain { launch_id: None })
            .map_err(|error| format!("core:{error}"))?;
        self.launch_workbench(None)
    }

    /// 唤起后台 Presenter；返回 `None` 表示这个后端不负责启动它。
    fn wake_presenter(&mut self) -> Option<Result<(), String>>;

    fn request_workbench(&mut self) -> Result<(String, u64), String> {
        let launch_id = format!(
            "{}-{}-{}",
            std::process::id(),
            unix_time_ms(),
            NEXT_WORKBENCH.fetch_add(1, Ordering::Relaxed),
        );
        let sequence = self
            .handle(CoreCommand::Ping)
            .map_err(|error| format!("core:{error}"))?
            .last()
            .map_or(0, |envelope| envelope.sequence);
        self.launch_workbench(Some(&launch_id))?;
        Ok((launch_id, sequence))
    }

    fn set_settings_batch(
        &mut self,
        values: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        self.store_settings(values)
    }
}

impl HostBackend for CoreIpcClient {
    fn handle(&mut self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String> {
        self.command(command)
    }

    fn confirm_live(&mut self) -> Result<(), String> {
        self.command(CoreCommand::Ping).map(|_| ())
    }

    fn events_after(&mut self, after: u64, wait_ms: u64) -> Result<hls_client::EventBatch, String> {
        self.wait_event_batch(after, wait_ms)
    }

    fn admit_handoff(&mut self, handoff_json: &str) -> Result<crate::CorePipeResponse, String> {
        self.request(&crate::CorePipeRequest::AdmitHandoff {
            request_id: 1,
            handoff_json: handoff_json.into(),
        })
    }

    #[cfg(test)]
    fn snapshot_tasks(&mut self) -> Result<Vec<TaskSnapshot>, String> {
        self.snapshot()
    }

    fn popup_settings(&mut self) -> Result<PopupSettingsSnapshot, String> {
        match self.load_settings()? {
            crate::CorePipeResponse::Settings {
                takeover_enabled,
                takeover_minimum_bytes,
                speed_limit_kib,
                speed_limit_enabled,
                quick_download_enabled,
                tvbox_endpoint,
                ..
            } => Ok(PopupSettingsSnapshot {
                takeover_enabled,
                takeover_minimum_bytes,
                quick_download_enabled,
                speed_limit_enabled,
                speed_limit_kib,
                tvbox_configured: !tvbox_endpoint.trim().is_empty(),
            }),
            other => Err(format!("unexpected takeover settings response: {other:?}")),
        }
    }

    fn store_settings(
        &mut self,
        values: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), String> {
        CoreIpcClient::store_settings(self, values)
    }

    fn store_credential(
        &mut self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String> {
        CoreIpcClient::store_credential(self, credential_ref, protected_blob, kind)
    }

    fn delete_credential(&mut self, credential_ref: &str) -> Result<(), String> {
        CoreIpcClient::delete_credential(self, credential_ref)
    }

    fn query_handoffs(
        &mut self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String> {
        CoreIpcClient::query_handoffs(self, handoff_id, client_request_id, pending_only)
    }

    fn subtitle(&mut self, request: Value) -> Result<Value, String> {
        match self.request(&crate::CorePipeRequest::Subtitle {
            request_id: 1,
            request,
        })? {
            crate::CorePipeResponse::Subtitle { result, .. } => Ok(result),
            crate::CorePipeResponse::Error { message, .. } => Err(message),
            _ => Err("桌面端不支持在线字幕，请更新 HLS Downloader".into()),
        }
    }

    fn launch_workbench(&mut self, launch_id: Option<&str>) -> Result<(), String> {
        match (crate::install_root(), launch_id) {
            (None, None) => Ok(()),
            (None, Some(_)) => Err("spawn:找不到桌面工作台安装目录".into()),
            (Some(root), None) => crate::spawn_desktop_ui(&root, None)
                .then_some(())
                .ok_or_else(|| "spawn:无法启动桌面工作台".into()),
            (Some(root), Some(_)) => crate::spawn_desktop_ui(&root, launch_id)
                .then_some(())
                .ok_or_else(|| "spawn:找不到或无法启动桌面工作台程序".into()),
        }
    }

    fn wake_presenter(&mut self) -> Option<Result<(), String>> {
        let root = crate::install_root().ok_or_else(|| "找不到主程序安装目录".to_string());
        Some(root.and_then(|root| crate::core_spawn::ensure_presenter(&root)))
    }
}
