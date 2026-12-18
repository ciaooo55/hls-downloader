//! Handoffs.

use super::*;

impl<B: HostBackend> NativeHostSession<B> {
    pub(super) fn offer(
        &mut self,
        message: &Value,
        allow_local_file: bool,
    ) -> Result<Value, String> {
        let payload = resource_payload(message)?;
        let inline = message
            .get("export_base64")
            .map(|value| value.as_str().ok_or("网页导出编码无效"))
            .transpose()?;
        if inline.is_some() && !allow_local_file {
            return Err("网页导出仅支持本地文件接管".into());
        }
        let request_id = payload
            .get("client_request_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !request_id.is_empty() {
            if let Some(existing) = self
                .core
                .query_handoffs(None, Some(request_id), false)
                .map_err(precommit_transport_error)?
                .into_iter()
                .filter_map(|encoded| serde_json::from_str::<Handoff>(&encoded).ok())
                .next_back()
            {
                self.ensure_presenter_for_handoff(&existing)?;
                let task = existing
                    .task_id
                    .as_deref()
                    .and_then(|task_id| self.core.get_task(task_id).ok().flatten());
                return Ok(
                    json!({"ok": true, "handoff": public_handoff(&existing, task.as_ref())}),
                );
            }
        } else {
            // Confirm the Core pipe is still live before admitting or launching UI,
            // so a stale session after tray Shutdown cannot spawn an orphan UI.
            self.core
                .confirm_live()
                .map_err(precommit_transport_error)?;
        }

        let id = next_handoff_id();
        let mut staged = None;
        let mut offer = if let Some(encoded) = inline {
            let path = stage_browser_export(
                &hls_client::default_v7_database_path(),
                &id,
                payload,
                encoded,
            )?;
            let mut local = payload.clone();
            local.insert("local_source_path".into(), json!(path));
            match parse_offer(&local, true) {
                Ok(offer) => {
                    staged = Some(path);
                    offer
                }
                Err(error) => {
                    let _ = std::fs::remove_file(path);
                    return Err(error);
                }
            }
        } else {
            parse_offer(payload, allow_local_file)?
        };
        let owned_credential_ref = if staged.is_some() {
            None
        } else {
            self.persist_browser_context(payload)?
        };
        offer.credential_ref = owned_credential_ref.clone();
        offer.handoff_id = id.clone();
        offer.filename = field(payload, "filename");
        offer.title = field(payload, "title");
        let handoff = Handoff {
            id: id.clone(),
            offer: offer.clone(),
            filename: filename(payload, &offer.url),
            title: field(payload, "title"),
            mime_type: field(payload, "mime_type"),
            size: offer.size,
            status: "pending".into(),
            presentation: "queued".into(),
            task_id: None,
            created_at_ms: unix_time_ms(),
            request_id: request_id.to_string(),
            suppression: None,
        };
        let encoded = serde_json::to_string(&handoff)
            .map_err(|error| format!("encode browser handoff: {error}"))?;
        // A transport failure may follow a successful commit. Keep its vaulted
        // context until receipt recovery; deleting it would break the winner.
        let admitted = match self.core.admit_handoff(&encoded) {
            Ok(crate::CorePipeResponse::Handoffs {
                items, next: None, ..
            }) if items.len() == 1 => match serde_json::from_str::<Handoff>(&items[0]) {
                Ok(admitted) => admitted,
                Err(_) => {
                    return Ok(
                        json!({"ok": false, "transport_error": true, "error": "桌面端未返回确认结果"}),
                    )
                }
            },
            Ok(crate::CorePipeResponse::Error { code, message, .. })
                if code == "handoff_failed" =>
            {
                if let Some(path) = staged {
                    let _ = std::fs::remove_file(path);
                }
                return self.rollback_browser_credential_on_error(
                    Err(message),
                    owned_credential_ref.as_deref(),
                );
            }
            Err(error) => return Ok(json!({"ok": false, "transport_error": true, "error": error})),
            _ => {
                return Ok(
                    json!({"ok": false, "transport_error": true, "error": "桌面端未返回确认结果"}),
                )
            }
        };
        if admitted.id != id {
            if let Some(path) = staged {
                let _ = std::fs::remove_file(path);
            }
        }
        if admitted.offer.credential_ref != owned_credential_ref {
            if let Some(credential_ref) = owned_credential_ref.as_deref() {
                if let Err(error) = self.core.delete_credential(credential_ref) {
                    crate::record_runtime_log(
                        "handoff_unused_context_cleanup_failed",
                        json!({"handoff_id": admitted.id, "error": error}),
                    );
                }
            }
        }
        self.ensure_presenter_for_handoff(&admitted)?;
        let task = admitted
            .task_id
            .as_deref()
            .and_then(|task_id| self.core.get_task(task_id).ok().flatten());
        let response = public_handoff(&admitted, task.as_ref());
        Ok(json!({"ok": true, "handoff": response}))
    }

    pub(super) fn download(&mut self, message: &Value) -> Result<Value, String> {
        let payload = resource_payload(message)?;
        let offer = parse_offer(payload, false)?;
        self.core
            .confirm_live()
            .map_err(precommit_transport_error)?;
        let owned_credential_ref = self.persist_browser_context(payload)?;
        let filename = filename(payload, &offer.url);
        let snapshot = self.create_download_task(
            TaskSpec {
                url: offer.url,
                resource_kind: offer.resource_kind,
                title: field(payload, "title"),
                filename,
                download_dir: String::new(),
                request_method: offer.request_method,
                credential_ref: owned_credential_ref.clone().or(offer.credential_ref),
                replay_context_ref: offer.replay_context_ref,
                concurrency: payload
                    .get("concurrency")
                    .and_then(Value::as_u64)
                    .and_then(|workers| u32::try_from(workers).ok())
                    .unwrap_or(0),
                speed_limit_kib: payload
                    .get("speed_limit_kib")
                    .and_then(Value::as_u64)
                    .and_then(|limit| u32::try_from(limit).ok())
                    .unwrap_or(0),
                checksum: None,
                expected_size: (offer.size > 0).then_some(offer.size),
                etag: field(payload, "etag"),
                last_modified: field(payload, "last_modified"),
                preferred_variant_id: offer.preferred_variant_id,
                preferred_bandwidth: payload
                    .get("preferred_bandwidth")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                preferred_height: payload
                    .get("preferred_height")
                    .and_then(Value::as_u64)
                    .and_then(|height| u32::try_from(height).ok())
                    .unwrap_or(0),
                source_page_url: offer.source_page_url,
                audio_url: offer.audio_url,
                resource_key: offer.resource_key,
                ..Default::default()
            },
            owned_credential_ref,
        )?;
        if snapshot
            .available_actions
            .iter()
            .any(|action| action == "start")
        {
            let events = self.core.handle(CoreCommand::TaskAction {
                task_id: snapshot.task_id.clone(),
                action: "start".into(),
            })?;
            ensure_task_started(&events, &snapshot.task_id)?;
        }
        Ok(json!({"ok": true, "task": snapshot, "activated": true}))
    }

    pub(super) fn create_download_task(
        &mut self,
        spec: TaskSpec,
        owned_credential_ref: Option<String>,
    ) -> Result<TaskSnapshot, String> {
        let result = self
            .core
            .handle(CoreCommand::CreateTask { spec })
            .and_then(|events| {
                let mut reused = None;
                let mut duplicate_error = None;
                for event in events {
                    match event.event {
                        CoreEvent::TaskCreated { snapshot } => return Ok((snapshot, true)),
                        CoreEvent::TaskUpdated { snapshot } if reused.is_none() => {
                            reused = Some(snapshot);
                        }
                        CoreEvent::DuplicateOffered { message, .. }
                            if duplicate_error.is_none() =>
                        {
                            duplicate_error = Some(message);
                        }
                        _ => {}
                    }
                }
                if let Some(snapshot) = reused {
                    return Ok((snapshot, false));
                }
                Err(duplicate_error.unwrap_or_else(|| "桌面端未返回新建任务快照".to_string()))
            });
        match result {
            Ok((snapshot, created)) => {
                if !created {
                    if let Some(reference) = owned_credential_ref {
                        self.core.delete_credential(&reference)?;
                    }
                }
                Ok(snapshot)
            }
            Err(error) => self
                .rollback_browser_credential_on_error(Err(error), owned_credential_ref.as_deref()),
        }
    }

    pub(super) fn rollback_browser_credential_on_error<T>(
        &mut self,
        result: Result<T, String>,
        owned_credential_ref: Option<&str>,
    ) -> Result<T, String> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if let Some(credential_ref) = owned_credential_ref {
                    if let Err(rollback_error) = self.core.delete_credential(credential_ref) {
                        return Err(format!(
                            "{error}; browser replay credential rollback failed: {rollback_error}"
                        ));
                    }
                }
                Err(error)
            }
        }
    }

    pub(super) fn handoff_status(&mut self, message: &Value) -> Result<Value, String> {
        let id = message
            .get("handoff_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let handoff = if id.is_empty() {
            let request_id = message
                .get("client_request_id")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "缺少交接ID或客户端请求ID".to_string())?;
            let found = self
                .core
                .query_handoffs(None, Some(request_id), false)?
                .into_iter()
                .filter_map(|row| serde_json::from_str::<Handoff>(&row).ok())
                .next_back();
            match found {
                Some(handoff) => handoff,
                // Absence is an observation, not proof that an earlier timed-out
                // request cannot still commit. Callers must retain uncertainty.
                None => return Ok(json!({"ok": true, "handoff": null})),
            }
        } else {
            self.handoff(id)?
        };
        let task = match handoff.task_id.as_deref() {
            Some(task_id) => self.core.get_task(task_id)?,
            None => None,
        };
        let mut receipt = public_handoff(&handoff, task.as_ref());
        // 仅在 Core 明确报告任务不存在时解锁插件按钮，保留原交接的接收结果。
        if handoff.status == "accepted" && handoff.task_id.is_some() && task.is_none() {
            receipt["task_missing"] = json!(true);
        }
        Ok(json!({"ok": true, "handoff": receipt}))
    }

    pub(super) fn accept_handoff(&mut self, message: &Value) -> Result<Value, String> {
        let id = message
            .get("handoff_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let filename = message
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let download_dir = message
            .get("download_dir")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.core.handle(CoreCommand::AcceptHandoff {
            handoff_id: id.clone(),
            filename,
            download_dir,
            allow_duplicate: false,
            trusted_ui: false,
            start_paused: message
                .get("start_paused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            queue_id: message
                .get("queue_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            spec_override: None,
        })?;
        self.handoff_status(&json!({"handoff_id": id}))
    }

    pub(super) fn reject_handoff(&mut self, message: &Value) -> Result<Value, String> {
        let id = message
            .get("handoff_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.core.handle(CoreCommand::RejectHandoff {
            handoff_id: id.clone(),
            suppress_site_kind: message
                .get("suppress_site_kind")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })?;
        self.handoff_status(&json!({"handoff_id": id}))
    }
}
