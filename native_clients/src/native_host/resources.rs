//! Resources.

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

pub(super) fn stage_browser_export(
    database: &std::path::Path,
    id: &str,
    payload: &Map<String, Value>,
    encoded: &str,
) -> Result<std::path::PathBuf, String> {
    if payload.contains_key("local_source_path")
        || !matches_local_payload_url(&field(payload, "url"))
        || field(payload, "filename").is_empty()
        || field(payload, "client_request_id").is_empty()
    {
        return Err("网页导出缺少文件信息或包含外部路径".into());
    }
    let size = payload
        .get("size")
        .and_then(Value::as_u64)
        .ok_or("缺少文件大小")?;
    if size > MAX_INLINE_EXPORT_BYTES as u64 || encoded.len() != (size as usize).div_ceil(3) * 4 {
        return Err("网页导出大小不匹配或超出限制".into());
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| "网页导出编码无效")?;
    if bytes.len() as u64 != size {
        return Err("网页导出内容不完整".into());
    }
    let dir = hls_client::profile_paths::browser_export_dir(database)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // id comes from next_handoff_id, never from a website or the proposed filename.
    let path = dir.join(format!("{id}.part"));
    let mut file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(error.to_string());
    }
    Ok(path)
}

impl<B: HostBackend> NativeHostSession<B> {
    pub(super) fn persist_browser_context(
        &mut self,
        payload: &Map<String, Value>,
    ) -> Result<Option<String>, String> {
        if !contains_browser_context(payload) {
            return Ok(None);
        }
        let mut context = Map::new();
        for key in [
            "cookie",
            "request_headers",
            "request_contexts",
            "request_body",
            "request_method",
            "referer",
            "origin",
            "user_agent",
        ] {
            if let Some(value) = payload.get(key) {
                context.insert(key.to_string(), value.clone());
            }
        }
        let serialized = serde_json::to_string(&Value::Object(context))
            .map_err(|error| format!("encode browser replay context: {error}"))?;
        let protected = CredentialVault.protect(&serialized)?;
        let credential_ref = next_credential_ref();
        self.core
            .store_credential(&credential_ref, &protected, "browser_replay")?;
        Ok(Some(credential_ref))
    }

    pub(super) fn handoff(&mut self, id: &str) -> Result<Handoff, String> {
        self.core
            .query_handoffs(Some(id), None, false)?
            .into_iter()
            .filter_map(|encoded| serde_json::from_str::<Handoff>(&encoded).ok())
            .next()
            .ok_or_else(|| "接管请求不存在或已过期".into())
    }

    pub(super) fn ensure_presenter_for_handoff(&mut self, handoff: &Handoff) -> Result<(), String> {
        let need = handoff_presenter_spawn_need(handoff);
        if need == PresenterSpawnNeed::None {
            return Ok(());
        }
        let Some(result) = self.core.wake_presenter() else {
            return Ok(());
        };
        match (need, result) {
            (_, Ok(())) | (PresenterSpawnNeed::None, _) => Ok(()),
            (PresenterSpawnNeed::RequiredConfirm, Err(error)) => Err(error),
            (PresenterSpawnNeed::BestEffortHud, Err(error)) => {
                crate::record_runtime_log(
                    "quick_download_presenter_wake_failed",
                    json!({
                        "handoff_id": handoff.id,
                        "task_id": handoff.task_id,
                        "error": error,
                    }),
                );
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PresenterSpawnNeed {
    None,
    RequiredConfirm,
    BestEffortHud,
}

pub(super) fn ensure_task_started(events: &[EventEnvelope], task_id: &str) -> Result<(), String> {
    for envelope in events {
        match &envelope.event {
            CoreEvent::Error { code, message } => {
                return Err(format!("启动下载失败 [{code}]: {message}"));
            }
            CoreEvent::TaskUpdated { snapshot } if snapshot.task_id == task_id => return Ok(()),
            _ => {}
        }
    }
    Err("桌面端未确认下载已启动".into())
}

pub(super) fn resource_payload(message: &Value) -> Result<&Map<String, Value>, String> {
    message
        .get("resource")
        .and_then(Value::as_object)
        .ok_or_else(|| "Native Messaging 缺少 resource".to_string())
}

pub(super) fn parse_offer(
    payload: &Map<String, Value>,
    allow_local_file: bool,
) -> Result<ResourceOffer, String> {
    let url = field(payload, "url");
    if url.is_empty() {
        return Err("资源 URL 为空".into());
    }
    let local_source_path = if allow_local_file {
        if !matches_local_payload_url(&url) {
            return Err("本地文件接管只接受 blob: 或 data: 资源".into());
        }
        let filename = field(payload, "filename");
        if filename.is_empty() {
            return Err("本地文件接管缺少已下载文件名".into());
        }
        let size = payload
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| "本地文件接管缺少有效文件大小".to_string())?;
        let source_path = field(payload, "local_source_path");
        let canonical = hls_client::request_validation::validate_local_source_path(
            &url,
            &source_path,
            Some(size),
        )?;
        Some(canonical.to_string_lossy().into_owned())
    } else {
        if payload.get("local_source_path").is_some() {
            return Err("本地文件路径只允许用于本地文件接管".into());
        }
        if !browser_resource_url_allowed(&url) {
            return Err("资源 URL 不受支持".into());
        }
        None
    };
    let audio_url = match payload.get("audio_url") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(raw)) => {
            if raw.chars().any(char::is_control) {
                return Err("音频流 URL 不受支持".into());
            }
            let trimmed = raw.trim().trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() {
                String::new()
            } else if allow_local_file {
                return Err("本地文件接管不支持独立音频流 URL".into());
            } else if trimmed.chars().nth(4096).is_some() {
                return Err("音频流 URL 过长".into());
            } else if !hls_client::request_validation::http_fetch_url_allowed(trimmed) {
                return Err("音频流 URL 不受支持".into());
            } else {
                trimmed.to_string()
            }
        }
        Some(_) => return Err("音频流 URL 格式无效".into()),
    };
    let explicit_resource_key = payload
        .get("resource_key")
        .and_then(Value::as_str)
        .filter(|raw| !raw.chars().any(char::is_control))
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty() && trimmed.chars().nth(4096).is_none());
    let resource_key = match explicit_resource_key {
        Some(explicit) => hls_client::request_validation::canonical_resource_key(explicit),
        None if allow_local_file => String::new(),
        None => hls_client::request_validation::canonical_resource_key(&url),
    };
    let resource_kind = if allow_local_file {
        ResourceKind::File
    } else {
        parse_resource_kind(
            payload
                .get("resource_kind")
                .and_then(Value::as_str)
                .unwrap_or("file"),
        )
    };
    let evidence = payload
        .get("evidence")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|value| value.chars().take(64).collect())
                .take(16)
                .collect()
        })
        .unwrap_or_default();
    let confidence = payload
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0) as f32;
    Ok(ResourceOffer {
        url,
        resource_kind,
        local_source_path,
        owner: field(payload, "owner").chars().take(160).collect(),
        evidence,
        confidence,
        source_page_url: field(payload, "source_page_url"),
        request_method: hls_client::request_validation::sanitize_http_method(&field(
            payload,
            "request_method",
        )),
        filename: field(payload, "filename"),
        title: field(payload, "title"),
        mime_type: field(payload, "mime_type"),
        preferred_variant_id: payload
            .get("preferred_variant_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.chars().any(char::is_control) && id.chars().nth(2048).is_none())
            .unwrap_or_default()
            .to_owned(),
        preferred_bandwidth: payload
            .get("preferred_bandwidth")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        preferred_height: payload
            .get("preferred_height")
            .and_then(Value::as_u64)
            .and_then(|height| u32::try_from(height).ok())
            .unwrap_or(0),
        audio_url,
        resource_key,
        // 浏览器捕获的是清单响应长度，不能用它校验下载并合流后的媒体文件。
        size: if matches!(
            resource_kind,
            ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live
        ) {
            0
        } else {
            payload.get("size").and_then(Value::as_u64).unwrap_or(0)
        },
        ..Default::default()
    })
}

pub(super) fn contains_browser_context(payload: &Map<String, Value>) -> bool {
    if payload
        .get("cookie")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || payload
            .get("request_body")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        || payload
            .get("referer")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        || payload
            .get("origin")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        || payload
            .get("user_agent")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    {
        return true;
    }
    let secret_key = |key: &str| {
        let key = key.to_ascii_lowercase();
        key.contains("cookie")
            || key.contains("authorization")
            || key.contains("token")
            || key.contains("password")
            || key.contains("secret")
    };
    for key in ["request_headers", "request_contexts", "replay_context"] {
        if let Some(value) = payload.get(key) {
            if let Some(object) = value.as_object() {
                if (key == "request_headers" && !object.is_empty())
                    || (key == "request_contexts"
                        && object.values().any(|context| {
                            context
                                .as_object()
                                .is_some_and(|context| !context.is_empty())
                        }))
                {
                    return true;
                }
                if object.keys().any(|name| secret_key(name)) {
                    return true;
                }
                if key == "request_contexts"
                    && object.values().any(|context| {
                        context
                            .as_object()
                            .is_some_and(|context| context.keys().any(|name| secret_key(name)))
                    })
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn parse_resource_kind(value: &str) -> ResourceKind {
    match value.to_ascii_lowercase().as_str() {
        "hls" => ResourceKind::Hls,
        "dash" => ResourceKind::Dash,
        "live" => ResourceKind::Live,
        "ftp" | "ftps" => ResourceKind::Ftp,
        "sftp" => ResourceKind::Sftp,
        _ => ResourceKind::File,
    }
}

pub(super) fn resource_kind_name(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::File => "file",
        ResourceKind::Hls => "hls",
        ResourceKind::Dash => "dash",
        ResourceKind::Live => "live",
        ResourceKind::Ftp => "ftp",
        ResourceKind::Sftp => "sftp",
    }
}

pub(super) fn filename(payload: &Map<String, Value>, url: &str) -> String {
    let explicit = field(payload, "filename");
    if !explicit.is_empty() {
        return explicit;
    }
    url.split(['?', '#'])
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("download")
        .to_string()
}

pub(super) fn field(payload: &Map<String, Value>, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(super) fn browser_resource_url_allowed(url: &str) -> bool {
    hls_client::request_validation::remote_resource_url_allowed(url)
}

pub(super) fn matches_local_payload_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("blob:") || lower.starts_with("data:")) && !url.chars().any(char::is_control)
}
