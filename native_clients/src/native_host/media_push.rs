//! Media push.

use super::*;

impl NativeHostSession {
    pub(super) fn media_push(&mut self, message: &Value) -> Result<Value, String> {
        let kind = match message.get("kind").and_then(Value::as_str) {
            Some(kind @ ("tvbox" | "cast")) => kind,
            _ => return Err("浏览器投送类型必须为 tvbox 或 cast".into()),
        };
        let payload = resource_payload(message)?;
        let url = field(payload, "url");
        let title = field(payload, "title");
        let title = if title.is_empty() {
            filename(payload, &url)
        } else {
            title
        };
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || url.chars().any(char::is_control)
        {
            return Err("浏览器投送地址无效".into());
        }
        let method = field(payload, "request_method");
        if !method.is_empty() && !method.eq_ignore_ascii_case("GET") {
            return Err("此媒体使用非 GET 请求，请先下载后投屏".into());
        }
        let explicit_request_id = message
            .get("request_id")
            .or_else(|| payload.get("client_request_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id.starts_with("media-push-")
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
            })
            .map(str::to_owned);
        if let Some(ref existing_id) = explicit_request_id {
            let queried = self
                .core
                .query_handoffs(Some(existing_id), None, false)
                .map_err(|error| {
                    if is_pipe_transport_error(&error) {
                        format!("precommit:{error}")
                    } else {
                        error
                    }
                })?;
            if let Some(existing) = queried
                .into_iter()
                .filter_map(|encoded| serde_json::from_str::<MediaPushRequest>(&encoded).ok())
                .find(|item| item.id == *existing_id)
            {
                if existing.status == "pending" {
                    self.prompt_media_push_ui(&existing.id);
                }
                return Ok(json!({
                    "ok": true,
                    "id": existing.id,
                    "kind": existing.push_kind,
                    "status": existing.status,
                    "message": existing.message,
                    "location": existing.location,
                }));
            }
        } else if matches!(&self.core, HostCore::Remote(_)) {
            self.core.handle(CoreCommand::Ping).map_err(|error| {
                if is_pipe_transport_error(&error) {
                    format!("precommit:{error}")
                } else {
                    error
                }
            })?;
        }
        let owned_credential_ref = self.persist_browser_context(payload).map_err(|error| {
            if is_pipe_transport_error(&error) {
                format!("precommit:{error}")
            } else {
                error
            }
        })?;
        let mime_type = match field(payload, "mime_type") {
            mime if !mime.is_empty() => mime,
            _ => match field(payload, "resource_kind").as_str() {
                "hls" | "live" => "application/vnd.apple.mpegurl".into(),
                "dash" => "application/dash+xml".into(),
                _ => String::new(),
            },
        };
        let request = MediaPushRequest {
            id: explicit_request_id.unwrap_or_else(|| {
                format!(
                    "media-push-{:x}-{}",
                    unix_time_ms(),
                    NEXT_HANDOFF.fetch_add(1, Ordering::Relaxed)
                )
            }),
            push_kind: kind.into(),
            url,
            title,
            mime_type,
            status: "pending".into(),
            message: "等待在桌面下载器中选择接收设备".into(),
            location: String::new(),
            credential_ref: owned_credential_ref.clone(),
            created_at_ms: unix_time_ms(),
        };
        let result = self.core.handle(CoreCommand::RequestMediaPush {
            request: request.clone(),
        });
        let events =
            self.rollback_browser_credential_on_error(result, owned_credential_ref.as_deref())?;
        let outcome = events
            .into_iter()
            .find_map(|event| match event.event {
                CoreEvent::MediaPushRequested { request: outcome }
                | CoreEvent::MediaPushResolved { request: outcome }
                    if outcome.id == request.id =>
                {
                    Some(outcome)
                }
                _ => None,
            })
            .unwrap_or(request);
        let pending_request_id = if outcome.status == "pending" {
            Some(outcome.id.clone())
        } else if outcome.status == "failed" {
            self.pending_media_push_id().ok().flatten()
        } else {
            None
        };
        if let Some(request_id) = pending_request_id {
            self.prompt_media_push_ui(&request_id);
        }
        Ok(json!({
            "ok": true,
            "id": outcome.id,
            "kind": outcome.push_kind,
            "status": outcome.status,
            "message": outcome.message,
            "location": outcome.location,
        }))
    }

    pub(super) fn media_push_status(&mut self, message: &Value) -> Result<Value, String> {
        let id = message
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(push) = self
            .core
            .query_handoffs(Some(id), None, false)?
            .into_iter()
            .filter_map(|encoded| serde_json::from_str::<MediaPushRequest>(&encoded).ok())
            .find(|item| item.id == id)
        else {
            return Ok(json!({
                "ok": false,
                "error": "投送请求不存在或已过期"
            }));
        };
        Ok(json!({
            "ok": true,
            "id": push.id,
            "kind": push.push_kind,
            "status": push.status,
            "message": push.message,
            "location": push.location,
        }))
    }

    pub(super) fn pending_media_push_id(&mut self) -> Result<Option<String>, String> {
        Ok(self
            .core
            .query_handoffs(None, None, true)?
            .into_iter()
            .filter_map(|encoded| serde_json::from_str::<MediaPushRequest>(&encoded).ok())
            .find(|request| request.status == "pending")
            .map(|request| request.id))
    }

    pub(super) fn prompt_media_push_ui(&mut self, request_id: &str) {
        if self.media_push_ui_request_id.as_deref() == Some(request_id) {
            return;
        }
        #[cfg(test)]
        let result = if let Some(opener) = self.workbench_opener.as_mut() {
            opener()
        } else {
            self.core.open_workbench()
        };
        #[cfg(not(test))]
        let result = self.core.open_workbench();
        match result {
            Ok(()) => {
                self.media_push_ui_request_id = Some(request_id.to_string());
            }
            Err(error) => {
                crate::record_runtime_log(
                    "media_push_open_workbench_failed",
                    json!({
                        "request_id": request_id,
                        "error": error,
                    }),
                );
            }
        }
    }
}
