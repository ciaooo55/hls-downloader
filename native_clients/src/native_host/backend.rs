//! Backend.

use super::*;

impl HostCore {
    pub(super) fn open_workbench(&mut self) -> Result<(), String> {
        self.handle(CoreCommand::OpenMain { launch_id: None })
            .map_err(|error| format!("core:{error}"))?;
        // In-process protocol fixtures must not launch a cached real desktop
        // binary. Packaged integration tests exercise the remote Core path.
        #[cfg(test)]
        if matches!(self, Self::Local(_)) {
            return Ok(());
        }
        if let Some(root) = crate::install_root() {
            if !crate::spawn_desktop_ui(&root, None) {
                return Err("spawn:无法启动桌面工作台".into());
            }
        }
        Ok(())
    }

    pub(super) fn request_workbench(&mut self) -> Result<(String, u64), String> {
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
        #[cfg(test)]
        if matches!(self, Self::Local(_)) {
            return Ok((launch_id, sequence));
        }
        let root = crate::install_root().ok_or("spawn:找不到桌面工作台安装目录")?;
        if !crate::spawn_desktop_ui(&root, Some(&launch_id)) {
            return Err("spawn:找不到或无法启动桌面工作台程序".into());
        }
        Ok((launch_id, sequence))
    }

    pub(super) fn events_after(
        &mut self,
        after: u64,
        wait_ms: u64,
    ) -> Result<hls_client::EventBatch, String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => {
                let _ = wait_ms;
                core.event_batch_after(after)
            }
            Self::Remote(client) => client.wait_event_batch(after, wait_ms),
        }
    }

    pub(super) fn admit_handoff(
        &mut self,
        handoff_json: &str,
    ) -> Result<crate::CorePipeResponse, String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => Ok(match core.admit_handoff(handoff_json) {
                Ok(encoded) => crate::CorePipeResponse::Handoffs {
                    request_id: 1,
                    items: vec![encoded],
                    next: None,
                },
                Err(message) => crate::CorePipeResponse::Error {
                    request_id: Some(1),
                    code: "handoff_failed".into(),
                    message,
                },
            }),
            Self::Remote(client) => client.request(&crate::CorePipeRequest::AdmitHandoff {
                request_id: 1,
                handoff_json: handoff_json.into(),
            }),
        }
    }

    pub(super) fn handle(
        &mut self,
        command: CoreCommand,
    ) -> Result<Vec<crate::EventEnvelope>, String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => core.handle(command),
            Self::Remote(client) => client.command(command),
        }
    }

    pub(super) fn snapshot_tasks(&mut self) -> Result<Vec<crate::TaskSnapshot>, String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => Ok(core.tasks()),
            Self::Remote(client) => client.snapshot(),
        }
    }

    pub(super) fn popup_settings(&mut self) -> Result<PopupSettingsSnapshot, String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => {
                let speed_limit_kib = core.store().setting_u64("download_speed_limit_kib", 0)?;
                let speed_limit_enabled = core
                    .store()
                    .setting_bool("download_speed_limit_enabled", speed_limit_kib > 0)?;
                let tvbox_configured = !core
                    .store()
                    .setting_string("tvbox_endpoint", "")?
                    .trim()
                    .is_empty();
                Ok(PopupSettingsSnapshot {
                    takeover_enabled: core
                        .store()
                        .setting_bool("browser_takeover_enabled", true)?,
                    takeover_minimum_bytes: core
                        .store()
                        .setting_u64("browser_takeover_minimum_bytes", 0)?,
                    quick_download_enabled: core
                        .store()
                        .setting_bool("browser_quick_download_enabled", false)?,
                    speed_limit_enabled,
                    speed_limit_kib,
                    tvbox_configured,
                })
            }
            Self::Remote(client) => match client.load_settings()? {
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
            },
        }
    }

    pub(super) fn set_settings_batch(
        &mut self,
        values: std::collections::BTreeMap<String, Value>,
    ) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        match self {
            #[cfg(test)]
            Self::Local(core) => core.store_mut().set_settings(&values),
            Self::Remote(client) => client.store_settings(values),
        }
    }

    pub(super) fn store_credential(
        &mut self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => {
                core.store_mut()
                    .store_credential(credential_ref, protected_blob, kind)
            }
            Self::Remote(client) => client.store_credential(credential_ref, protected_blob, kind),
        }
    }

    pub(super) fn delete_credential(&mut self, credential_ref: &str) -> Result<(), String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => core.store_mut().delete_credential(credential_ref),
            Self::Remote(client) => client.delete_credential(credential_ref),
        }
    }

    #[cfg(test)]
    pub(super) fn save_handoff(
        &mut self,
        handoff_id: &str,
        json: &str,
        status: &str,
        task_id: Option<&str>,
        created_at_ms: u64,
    ) -> Result<(), String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => {
                core.store_mut()
                    .save_handoff(handoff_id, json, status, task_id, created_at_ms)
            }
            Self::Remote(client) => {
                client.save_handoff(handoff_id, json, status, task_id, created_at_ms)
            }
        }
    }

    pub(super) fn query_handoffs(
        &mut self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String> {
        match self {
            #[cfg(test)]
            Self::Local(core) => {
                core.store()
                    .query_handoffs(handoff_id, client_request_id, pending_only)
            }
            Self::Remote(client) => {
                client.query_handoffs(handoff_id, client_request_id, pending_only)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn local(&self) -> &crate::PersistentCore {
        match self {
            Self::Local(core) => core,
            Self::Remote(_) => panic!("test expected local core"),
        }
    }
}
