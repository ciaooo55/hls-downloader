//! Handoff.

use super::*;

impl CoreCoordinator {
    pub(super) fn offer_eligible_for_armed_refresh(offer: &crate::ResourceOffer) -> bool {
        let url = offer.url.trim();
        offer.local_source_path.is_none()
            && !url.is_empty()
            && crate::http_engine::remote_resource_url_allowed(url)
    }

    pub(super) fn validate_refresh_offer_urls(
        offer: &crate::ResourceOffer,
        allowed_hosts: &str,
    ) -> Result<(), String> {
        let url = offer.url.trim();
        if !crate::http_engine::remote_resource_url_allowed(url) {
            return Err("下载地址无效或不安全".into());
        }
        if !crate::net_policy::url_allowed(url, allowed_hosts) {
            return Err("地址不在允许的域名白名单中".into());
        }
        let refreshed_audio = offer.audio_url.trim();
        if !refreshed_audio.is_empty() {
            if !crate::http_engine::remote_resource_url_allowed(refreshed_audio)
                || !crate::http_engine::http_fetch_url_allowed(refreshed_audio)
            {
                return Err("音轨下载地址无效或不安全".into());
            }
            if !crate::net_policy::url_allowed(refreshed_audio, allowed_hosts) {
                return Err("音轨下载地址不在允许的域名白名单中".into());
            }
        }
        Ok(())
    }

    pub(crate) fn offer_matches_armed_refresh_task(
        current: &TaskSpec,
        offer: &crate::ResourceOffer,
    ) -> bool {
        if !Self::offer_eligible_for_armed_refresh(offer) {
            return false;
        }
        if current.resource_kind != offer.resource_kind {
            return false;
        }
        let current_dual_track = !current.audio_url.trim().is_empty();
        let offer_dual_track = !offer.audio_url.trim().is_empty();
        if current_dual_track != offer_dual_track {
            return false;
        }

        let current_key = if !current.resource_key.trim().is_empty() {
            current.resource_key.trim().to_string()
        } else {
            crate::http_engine::canonical_url_key(&current.url)
        };
        let offer_key = if !offer.resource_key.trim().is_empty() {
            offer.resource_key.trim().to_string()
        } else {
            crate::http_engine::canonical_url_key(&offer.url)
        };
        if !current_key.is_empty() && current_key == offer_key {
            return true;
        }

        // 资源标识不同且两个来源页都已知时，同站同名不足以替换原任务。
        let both_pages_known =
            !current.source_page_url.trim().is_empty() && !offer.source_page_url.trim().is_empty();
        let same_exact_page = both_pages_known
            && crate::http_engine::http_fetch_url_allowed(&current.source_page_url)
            // 来源页的 e、t 等参数可能标识不同剧集，不能套用下载地址的签名过滤。
            && crate::duplicate::canonicalize_url(&current.source_page_url)
                == crate::duplicate::canonicalize_url(&offer.source_page_url);
        if both_pages_known && !same_exact_page {
            return false;
        }

        if !same_exact_page
            && !refresh_url_host(&current.url)
                .zip(refresh_url_host(&offer.url))
                .is_some_and(|(left, right)| refresh_same_site_or_host(&left, &right))
        {
            return false;
        }

        let cur_name = current.filename.trim();
        let cur_url_name = refresh_url_basename(&current.url);
        let offer_name = if !offer.filename.trim().is_empty() {
            offer.filename.trim().to_string()
        } else {
            refresh_url_basename(&offer.url)
        };

        let is_stream_or_dual_track = current_dual_track
            || matches!(
                current.resource_kind,
                crate::ResourceKind::Hls | crate::ResourceKind::Dash | crate::ResourceKind::Live
            );

        let cur_ext = refresh_specific_extension(if !cur_name.is_empty() {
            cur_name
        } else {
            &cur_url_name
        });
        let offer_ext = refresh_specific_extension(&offer_name);
        if let (Some(left_ext), Some(right_ext)) = (cur_ext.as_deref(), offer_ext.as_deref()) {
            let compatible = left_ext.eq_ignore_ascii_case(right_ext)
                || (is_stream_or_dual_track
                    && refresh_is_compatible_stream_ext(left_ext)
                    && refresh_is_compatible_stream_ext(right_ext));
            if !compatible {
                return false;
            }
        }

        let name_matches = !offer_name.is_empty()
            && ((!cur_name.is_empty() && offer_name.eq_ignore_ascii_case(cur_name))
                || (!cur_url_name.is_empty() && offer_name.eq_ignore_ascii_case(&cur_url_name)));
        if name_matches {
            return same_exact_page || !refresh_is_generic_filename(&offer_name);
        }

        if is_stream_or_dual_track {
            let height_compatible = current.preferred_height == 0
                || offer.preferred_height == 0
                || current.preferred_height == offer.preferred_height;
            if same_exact_page && height_compatible {
                return true;
            }
        } else if current.resource_kind == crate::ResourceKind::File
            && offer.filename.trim().is_empty()
            && same_exact_page
        {
            return true;
        }

        false
    }

    pub(super) fn is_armed_refresh_for_task(&self, task_id: &str) -> bool {
        let Ok(mut guard) = self.armed_refresh.lock() else {
            return false;
        };
        match guard.as_ref() {
            Some(armed) if Instant::now() < armed.expires_at => armed.task_id == task_id,
            Some(_) => {
                *guard = None;
                false
            }
            None => false,
        }
    }

    fn task_allows_armed_refresh(snapshot: &crate::TaskSnapshot) -> bool {
        !matches!(
            snapshot.status.as_str(),
            "completed" | "done" | "canceled" | "cancelled"
        ) && !is_unpausable_live_file(snapshot)
    }

    fn credential_json_has_auth_secret(value: &serde_json::Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };
        if object
            .get("cookie")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|cookie| !cookie.trim().is_empty())
        {
            return true;
        }
        let is_auth_header = |name: &str| {
            let lower = name.to_ascii_lowercase();
            lower == "cookie"
                || lower == "authorization"
                || lower == "proxy-authorization"
                || lower.contains("token")
                || lower.contains("api-key")
                || lower.contains("apikey")
                || lower.contains("secret")
        };
        if object
            .get("request_headers")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|headers| {
                headers.iter().any(|(name, val)| {
                    is_auth_header(name) && val.as_str().is_some_and(|text| !text.trim().is_empty())
                })
            })
        {
            return true;
        }
        if object
            .get("request_contexts")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|contexts| contexts.values().any(Self::credential_json_has_auth_secret))
        {
            return true;
        }
        false
    }

    fn stored_credential_auth_secret(core: &PersistentCore, credential_ref: &str) -> Option<bool> {
        let blob = core.store().load_credential(credential_ref).ok()??;
        let plain = crate::CredentialVault.unprotect(&blob).ok().unwrap_or(blob);
        let parsed = serde_json::from_str::<serde_json::Value>(&plain).ok()?;
        Some(Self::credential_json_has_auth_secret(&parsed))
    }

    pub(super) fn build_refreshed_spec(
        core: &PersistentCore,
        current: &TaskSpec,
        offer: &crate::ResourceOffer,
    ) -> TaskSpec {
        let mut spec = refreshed_task_url(current, &offer.url);
        if !offer.audio_url.trim().is_empty() {
            spec.audio_url = offer.audio_url.trim().to_string();
            spec.expected_size = None;
        }
        // refreshed_task_url 已按同源规则保留或清空既有 credential_ref / replay_context_ref。
        // 仅当新 offer 确实带来凭据且不会用空 Cookie 浏览器上下文覆盖已有同源登录凭据时替换。
        if let Some(offer_cred) = offer
            .credential_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let keep_existing = spec
                .credential_ref
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_some_and(|existing_ref| {
                    Self::stored_credential_auth_secret(core, existing_ref) == Some(true)
                        && Self::stored_credential_auth_secret(core, offer_cred) == Some(false)
                });
            if !keep_existing {
                spec.credential_ref = Some(offer_cred.to_string());
            }
        }
        if let Some(offer_replay) = offer
            .replay_context_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            spec.replay_context_ref = Some(offer_replay.to_string());
        }
        if !offer.source_page_url.trim().is_empty() {
            spec.source_page_url = offer.source_page_url.trim().to_string();
        }
        if !offer.request_method.trim().is_empty() {
            spec.request_method = crate::http_engine::sanitize_http_method(&offer.request_method);
        }
        spec
    }

    fn pause_active_worker_before_refresh(
        &self,
        task_id: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let mut events = Vec::new();
        if !self.worker_is_active(task_id)? {
            return Ok(events);
        }
        let (can_pause, is_terminal) = self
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
            events.extend(self.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: "pause".into(),
            })?);
            self.wait_for_worker_stop(task_id)?;
        } else if is_terminal {
            self.wait_for_worker_stop(task_id)?;
        } else {
            return Err("当前任务正在录制直播且不支持暂停，请先停止录制后再刷新地址".into());
        }
        Ok(events)
    }

    pub(super) fn arm_task_refresh(&self, task_id: &str) -> Result<Vec<EventEnvelope>, String> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            if let Ok(mut guard) = self.armed_refresh.lock() {
                *guard = None;
            }
            return Ok(Vec::new());
        }
        let mut core = self.lock()?;
        if core.task_spec(task_id).is_none() {
            return Err(format!("unknown task {task_id}"));
        }
        let Some(snapshot) = core.snapshot(task_id) else {
            return Err(format!("unknown task {task_id}"));
        };
        if !Self::task_allows_armed_refresh(snapshot) {
            return Err("当前任务状态不支持浏览器辅助刷新地址".into());
        }
        *self
            .armed_refresh
            .lock()
            .map_err(|_| "armed refresh mutex poisoned".to_string())? = Some(ArmedTaskRefresh {
            task_id: task_id.to_string(),
            expires_at: Instant::now() + ARMED_TASK_REFRESH_TTL,
        });
        core.emit(CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: "已进入刷新地址模式：请在浏览器重新点击该下载链接".into(),
        })
    }

    pub(super) fn clear_armed_refresh_for_task(&self, task_id: &str) {
        if let Ok(mut guard) = self.armed_refresh.lock() {
            if guard.as_ref().is_some_and(|armed| armed.task_id == task_id) {
                *guard = None;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn expire_armed_refresh_for_test(&self) {
        if let Ok(mut guard) = self.armed_refresh.lock() {
            if let Some(armed) = guard.as_mut() {
                armed.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
    }

    pub(super) fn auto_resume_refreshed_task(
        &self,
        task_id: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let mut events = Vec::new();
        if let Ok(mut map) = self.retries.lock() {
            map.remove(task_id);
        }
        events.extend(self.pause_active_worker_before_refresh(task_id)?);
        let next_action = self.lock()?.snapshot(task_id).cloned().and_then(|task| {
            ["resume", "retry", "start"]
                .into_iter()
                .find(|candidate| task.available_actions.iter().any(|item| item == candidate))
        });
        if let Some(action) = next_action {
            events.extend(self.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: action.into(),
            })?);
        }
        Ok(events)
    }

    pub(super) fn try_consume_armed_refresh_offer(
        &self,
        offer: &crate::ResourceOffer,
    ) -> Result<Option<Vec<EventEnvelope>>, String> {
        if !Self::offer_eligible_for_armed_refresh(offer) {
            return Ok(None);
        }
        let candidate_task_id = {
            let core = self.lock()?;
            let mut guard = self
                .armed_refresh
                .lock()
                .map_err(|_| "armed refresh mutex poisoned".to_string())?;
            let armed_task_id = match guard.as_ref() {
                Some(armed) if Instant::now() < armed.expires_at => {
                    let task_id = armed.task_id.clone();
                    match (core.task_spec(&task_id), core.snapshot(&task_id)) {
                        (Some(current), Some(snapshot))
                            if Self::task_allows_armed_refresh(snapshot) =>
                        {
                            Self::offer_matches_armed_refresh_task(current, offer)
                                .then_some(task_id)
                        }
                        _ => {
                            *guard = None;
                            None
                        }
                    }
                }
                Some(_) => {
                    *guard = None;
                    None
                }
                None => None,
            };
            drop(guard);
            let Some(task_id) = armed_task_id else {
                return Ok(None);
            };
            let allowed_hosts = core.store().setting_string("allowed_hosts", "")?;
            Self::validate_refresh_offer_urls(offer, &allowed_hosts)?;
            task_id
        };
        let mut events = self.pause_active_worker_before_refresh(&candidate_task_id)?;
        let committed = {
            let mut core = self.lock()?;
            if !self.is_armed_refresh_for_task(&candidate_task_id) {
                return Ok(None);
            }
            let Some(snapshot) = core.snapshot(&candidate_task_id) else {
                self.clear_armed_refresh_for_task(&candidate_task_id);
                return Ok(None);
            };
            if !Self::task_allows_armed_refresh(snapshot) {
                self.clear_armed_refresh_for_task(&candidate_task_id);
                return Ok(None);
            }
            let current = core
                .task_spec(&candidate_task_id)
                .cloned()
                .ok_or_else(|| format!("unknown task {candidate_task_id}"))?;
            if !Self::offer_matches_armed_refresh_task(&current, offer) {
                return Ok(None);
            }
            let allowed_hosts = core.store().setting_string("allowed_hosts", "")?;
            Self::validate_refresh_offer_urls(offer, &allowed_hosts)?;
            let spec = Self::build_refreshed_spec(&core, &current, offer);
            let refresh_events =
                core.apply_armed_refresh(&candidate_task_id, spec, offer.handoff_id.clone(), None)?;
            self.clear_armed_refresh_for_task(&candidate_task_id);
            refresh_events
        };
        events.extend(committed);
        if let Ok(resumed) = self.auto_resume_refreshed_task(&candidate_task_id) {
            events.extend(resumed);
        }
        Ok(Some(events))
    }

    pub(super) fn prepare_quick_handoff_spec(
        &self,
        offer: &crate::ResourceOffer,
    ) -> Result<Option<(TaskSpec, String)>, String> {
        let settings = self.settings()?;
        if !settings.quick_download_enabled
            || self.require_legal().is_err()
            || !PersistentCore::offer_eligible_for_quick_accept(offer)
        {
            return Ok(None);
        }
        let filename = if !offer.filename.trim().is_empty() {
            offer.filename.clone()
        } else {
            offer
                .url
                .split(['?', '#'])
                .next()
                .unwrap_or(&offer.url)
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or("download")
                .to_string()
        };
        let (base_spec, base_explicit_proxy) = match self
            .apply_defaults_to_spec_with_explicit_proxy(
                TaskSpec {
                    url: offer.url.clone(),
                    resource_kind: offer.resource_kind,
                    local_source_path: offer.local_source_path.clone(),
                    title: if offer.title.trim().is_empty() {
                        filename.clone()
                    } else {
                        offer.title.clone()
                    },
                    filename,
                    queue_id: crate::DEFAULT_QUEUE_ID.into(),
                    request_method: offer.request_method.clone(),
                    mime_type: offer.mime_type.clone(),
                    credential_ref: offer.credential_ref.clone(),
                    replay_context_ref: offer.replay_context_ref.clone(),
                    expected_size: if offer.local_source_path.is_some() {
                        Some(offer.size)
                    } else {
                        (offer.audio_url.trim().is_empty() && offer.size > 0).then_some(offer.size)
                    },
                    preferred_bandwidth: offer.preferred_bandwidth,
                    preferred_height: offer.preferred_height,
                    preferred_variant_id: offer.preferred_variant_id.clone(),
                    source_page_url: offer.source_page_url.clone(),
                    audio_url: offer.audio_url.clone(),
                    resource_key: offer.resource_key.clone(),
                    ..Default::default()
                },
                false,
            ) {
            Ok(pair) => pair,
            Err(_) => return Ok(None),
        };
        let (expanded, explicit_proxy) = match self.expand_create_with_explicit_and_proxy(
            base_spec,
            &ExplicitTaskSpecOverrides::default(),
            &base_explicit_proxy,
            false,
        ) {
            Ok(mut list) if list.len() == 1 => match list.pop() {
                Some(triple) => triple,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        let sealed = match seal_spec_secrets(self, expanded) {
            Ok(spec) => spec,
            Err(_) => return Ok(None),
        };
        Ok(Some((sealed, explicit_proxy)))
    }

    pub(crate) fn admit_handoff(&self, handoff_json: &str) -> Result<String, String> {
        let mut original: crate::contract::BrowserHandoff = serde_json::from_str(handoff_json)
            .map_err(|error| format!("decode browser handoff: {error}"))?;
        let mut handoff = crate::url_credentials::redact_urls(original.clone())?;
        if handoff.id.trim().is_empty()
            || handoff.offer.handoff_id != handoff.id
            || handoff.status != "pending"
            || handoff.presentation != "queued"
            || handoff.task_id.is_some()
        {
            return Err("浏览器交接初始状态无效".into());
        }
        let has_armed = self
            .armed_refresh
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some());
        if !has_armed {
            let quick_policy = match self.prepare_quick_handoff_spec(&original.offer)? {
                Some((spec, ep)) => {
                    crate::core_service::QuickHandoffPolicy::Prepared(Box::new(spec), ep)
                }
                None => crate::core_service::QuickHandoffPolicy::Disabled,
            };
            let (encoded, quick_task_id) = self
                .lock()?
                .admit_handoff_with_quick_spec(handoff_json, quick_policy)?;
            if quick_task_id.is_some() {
                let _ = self.start_next_queued(false);
            }
            return Ok(encoded);
        }
        let (armed_task_id, encoded) = {
            let core = self.lock()?;
            if !handoff.request_id.is_empty() {
                if let Some(existing) = core
                    .store()
                    .query_handoffs(None, Some(&handoff.request_id), false)?
                    .pop()
                {
                    return Ok(existing);
                }
            }
            if !core
                .store()
                .query_handoffs(Some(&handoff.id), None, false)?
                .is_empty()
            {
                return Err("交接编号已属于另一请求".into());
            }
            let armed_task_id = if Self::offer_eligible_for_armed_refresh(&original.offer) {
                let mut guard = self
                    .armed_refresh
                    .lock()
                    .map_err(|_| "armed refresh mutex poisoned".to_string())?;
                match guard.as_ref() {
                    Some(armed) if Instant::now() < armed.expires_at => {
                        let task_id = armed.task_id.clone();
                        match (core.task_spec(&task_id), core.snapshot(&task_id)) {
                            (Some(current), Some(snapshot))
                                if Self::task_allows_armed_refresh(snapshot) =>
                            {
                                Self::offer_matches_armed_refresh_task(current, &original.offer)
                                    .then_some(task_id)
                            }
                            _ => {
                                *guard = None;
                                None
                            }
                        }
                    }
                    Some(_) => {
                        *guard = None;
                        None
                    }
                    None => None,
                }
            } else {
                None
            };
            let Some(armed_task_id) = armed_task_id else {
                drop(core);
                let quick_policy = match self.prepare_quick_handoff_spec(&original.offer)? {
                    Some((spec, ep)) => {
                        crate::core_service::QuickHandoffPolicy::Prepared(Box::new(spec), ep)
                    }
                    None => crate::core_service::QuickHandoffPolicy::Disabled,
                };
                let (encoded, quick_task_id) = self
                    .lock()?
                    .admit_handoff_with_quick_spec(handoff_json, quick_policy)?;
                if quick_task_id.is_some() {
                    let _ = self.start_next_queued(false);
                }
                return Ok(encoded);
            };
            let allowed_hosts = core.store().setting_string("allowed_hosts", "")?;
            Self::validate_refresh_offer_urls(&original.offer, &allowed_hosts)?;
            drop(core);
            self.pause_active_worker_before_refresh(&armed_task_id)?;
            let mut core = self.lock()?;
            if !handoff.request_id.is_empty() {
                if let Some(existing) = core
                    .store()
                    .query_handoffs(None, Some(&handoff.request_id), false)?
                    .pop()
                {
                    return Ok(existing);
                }
            }
            if !core
                .store()
                .query_handoffs(Some(&handoff.id), None, false)?
                .is_empty()
            {
                return Err("交接编号已属于另一请求".into());
            }
            let still_eligible = self.is_armed_refresh_for_task(&armed_task_id)
                && core
                    .snapshot(&armed_task_id)
                    .is_some_and(Self::task_allows_armed_refresh)
                && core.task_spec(&armed_task_id).is_some_and(|current| {
                    Self::offer_matches_armed_refresh_task(current, &original.offer)
                });
            if !still_eligible {
                drop(core);
                let quick_policy = match self.prepare_quick_handoff_spec(&original.offer)? {
                    Some((spec, ep)) => {
                        crate::core_service::QuickHandoffPolicy::Prepared(Box::new(spec), ep)
                    }
                    None => crate::core_service::QuickHandoffPolicy::Disabled,
                };
                let (encoded, quick_task_id) = self
                    .lock()?
                    .admit_handoff_with_quick_spec(handoff_json, quick_policy)?;
                if quick_task_id.is_some() {
                    let _ = self.start_next_queued(false);
                }
                return Ok(encoded);
            }
            let current = core
                .task_spec(&armed_task_id)
                .cloned()
                .ok_or_else(|| format!("unknown task {armed_task_id}"))?;
            let allowed_hosts = core.store().setting_string("allowed_hosts", "")?;
            Self::validate_refresh_offer_urls(&original.offer, &allowed_hosts)?;
            let spec = Self::build_refreshed_spec(&core, &current, &original.offer);
            original.status = "accepted".into();
            original.task_id = Some(armed_task_id.clone());
            handoff.status = "accepted".into();
            handoff.task_id = Some(armed_task_id.clone());
            let encoded = serde_json::to_string(&handoff)
                .map_err(|error| format!("encode browser handoff: {error}"))?;
            core.apply_armed_refresh(&armed_task_id, spec, handoff.id.clone(), Some(original))?;
            self.clear_armed_refresh_for_task(&armed_task_id);
            (armed_task_id, encoded)
        };
        if let Err(error) = self.auto_resume_refreshed_task(&armed_task_id) {
            crate::record_runtime_log(
                "armed_refresh_resume_failed",
                serde_json::json!({"task_id": armed_task_id, "error": error}),
            );
        }
        Ok(encoded)
    }
}

impl CoreCoordinator {
    pub(super) fn require_legal(&self) -> Result<(), String> {
        let settings = self.settings()?;
        if settings.legal_accepted
            && (settings.legal_terms_version.is_empty()
                || settings.legal_terms_version == crate::LEGAL_TERMS_VERSION)
        {
            if settings.legal_terms_version.is_empty() {
                let _ = self.set_setting(
                    "legal_terms_version",
                    Value::String(crate::LEGAL_TERMS_VERSION.into()),
                );
            }
            return Ok(());
        }
        Err("legal terms not accepted".into())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn accept_handoff_command(
        &self,
        handoff_id: String,
        filename: String,
        download_dir: String,
        trusted_ui: bool,
        allow_duplicate: bool,
        start_paused: bool,
        queue_id: String,
        spec_override: Option<Box<TaskSpec>>,
    ) -> Result<Vec<EventEnvelope>, String> {
        let _handoff_guard = self.enter_in_flight_handoff(&handoff_id)?;
        self.require_legal()?;
        let download_dir = download_dir.trim().to_string();
        let trust_download_dir = trusted_ui && !download_dir.is_empty();
        if trust_download_dir {
            reject_path_escape(&download_dir)?;
        }
        let Some(offer) = self.lock()?.pending_handoff(&handoff_id) else {
            return Err("接管请求不存在或已过期".into());
        };
        let filename = if filename.trim().is_empty() {
            if offer.filename.trim().is_empty() {
                offer
                    .url
                    .split(['?', '#'])
                    .next()
                    .unwrap_or(&offer.url)
                    .rsplit('/')
                    .find(|part| !part.is_empty())
                    .unwrap_or("download")
                    .to_string()
            } else {
                offer.filename.clone()
            }
        } else {
            filename
        };
        let queue_id = queue_id.trim().to_string();
        let mut raw_spec = TaskSpec {
            url: offer.url.clone(),
            resource_kind: offer.resource_kind,
            local_source_path: offer.local_source_path.clone(),
            title: if offer.title.trim().is_empty() {
                filename.clone()
            } else {
                offer.title.clone()
            },
            filename,
            download_dir,
            start_paused,
            queue_id: if queue_id.is_empty() {
                crate::DEFAULT_QUEUE_ID.into()
            } else {
                queue_id
            },
            allow_duplicate: trusted_ui && allow_duplicate,
            preserve_existing_output: trusted_ui && allow_duplicate,
            request_method: offer.request_method.clone(),
            mime_type: offer.mime_type.clone(),
            credential_ref: offer.credential_ref.clone(),
            replay_context_ref: offer.replay_context_ref.clone(),
            expected_size: if offer.local_source_path.is_some() {
                Some(offer.size)
            } else {
                (offer.audio_url.trim().is_empty() && offer.size > 0).then_some(offer.size)
            },
            preferred_bandwidth: offer.preferred_bandwidth,
            preferred_height: offer.preferred_height,
            preferred_variant_id: offer.preferred_variant_id.clone(),
            source_page_url: offer.source_page_url.clone(),
            audio_url: offer.audio_url.clone(),
            resource_key: offer.resource_key.clone(),
            ..Default::default()
        };
        let from_editor_override = spec_override.is_some();
        let mut explicit = ExplicitTaskSpecOverrides {
            download_dir: raw_spec.download_dir.trim().to_string(),
            ..Default::default()
        };
        if let Some(override_spec) = spec_override {
            explicit = ExplicitTaskSpecOverrides::from_raw(&override_spec);
            if explicit.download_dir.is_empty() {
                explicit.download_dir = raw_spec.download_dir.trim().to_string();
            }
            let override_trimmed = override_spec.url.trim();
            if !override_trimmed.is_empty() {
                drop_cross_origin_task_secrets(&mut raw_spec, &offer.url, override_trimmed);
            }
            crate::core_runtime::merge_handoff_spec_override(
                &mut raw_spec,
                &offer.url,
                *override_spec,
            );
        }
        let (spec, parent_explicit_proxy) =
            self.apply_defaults_to_spec_with_explicit_proxy(raw_spec, trust_download_dir)?;
        let parent_url = spec.url.clone();
        let expanded = self.expand_create_with_explicit_and_proxy(
            spec,
            &explicit,
            &parent_explicit_proxy,
            trust_download_dir,
        )?;
        let mut events = Vec::new();
        for (index, (item, item_ep)) in expanded.into_iter().enumerate() {
            let guard_id = (index == 0).then_some(handoff_id.as_str());
            let child_explicit = if item.url == parent_url {
                explicit.headers.clone()
            } else {
                explicit.for_child_headers(&parent_url, &item.url)
            };
            events.extend(self.dispatch_created_for_handoff_with_explicit(
                item,
                guard_id,
                &child_explicit,
                &item_ep,
            )?);
        }
        self.start_next_queued(false)?;
        let has_committed_task = events.iter().any(|envelope| {
            matches!(
                &envelope.event,
                CoreEvent::TaskCreated { .. } | CoreEvent::TaskUpdated { .. }
            )
        });
        let has_duplicate_blocked = events
            .iter()
            .any(|envelope| matches!(&envelope.event, CoreEvent::DuplicateOffered { .. }));
        if from_editor_override && !has_committed_task && has_duplicate_blocked {
            return Ok(events);
        }
        let task_id = events.iter().find_map(|envelope| match &envelope.event {
            CoreEvent::TaskCreated { snapshot } | CoreEvent::TaskUpdated { snapshot } => {
                Some(snapshot.task_id.clone())
            }
            CoreEvent::DuplicateOffered { task_id, .. } => Some(task_id.clone()),
            _ => None,
        });
        let mut core = self.lock()?;
        events.extend(core.emit(CoreEvent::HandoffResolved {
            handoff_id: handoff_id.clone(),
            task_id,
        })?);
        // Only remove the live offer after its resolved row and event checkpoint commit.
        // A persistence failure must leave the offer retryable in this process.
        let _ = core.take_pending_handoff(&handoff_id);
        Ok(events)
    }

    pub(super) fn present_handoff_command(
        &self,
        handoff_id: String,
        ok: bool,
        presenter_id: String,
    ) -> Result<Vec<EventEnvelope>, String> {
        if handoff_id.trim().is_empty() {
            return Err("接管请求缺少编号".into());
        }
        let presenter_id = presenter_id.trim();
        if ok && presenter_id.is_empty() {
            return Err("下载确认窗口缺少身份标识".into());
        }
        let mut core = self.lock()?;
        let mut updated = false;
        for encoded in core
            .store()
            .query_handoffs(Some(&handoff_id), None, false)?
        {
            let Ok(mut value) = serde_json::from_str::<Value>(&encoded) else {
                continue;
            };
            if value.get("id").and_then(Value::as_str) != Some(handoff_id.as_str()) {
                continue;
            }
            let current = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            if matches!(
                current,
                "accepted" | "rejected" | "canceled" | "expired" | "failed"
            ) {
                return Err("接管请求已结束".into());
            }
            let now = handoff_now_ms();
            let presentation = value
                .get("presentation")
                .and_then(Value::as_str)
                .unwrap_or("queued")
                .to_string();
            let owner = value
                .get("presentation_owner")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let lease_until = value
                .get("presentation_lease_until_ms")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let workbench_from = ok
                .then(|| presenter_id.strip_prefix("workbench:"))
                .flatten()
                .map(str::trim);
            if ok
                && workbench_from.is_none()
                && matches!(presentation.as_str(), "fallback" | "workbench")
            {
                return Err("接管请求已由主窗口处理".into());
            }
            if let Some(prev_presenter) = workbench_from {
                if !owner.is_empty()
                    && owner != prev_presenter
                    && owner != "workbench"
                    && lease_until > now
                {
                    return Err("接管请求已由另一个确认窗口处理".into());
                }
            } else if ok && !owner.is_empty() && owner != presenter_id && lease_until > now {
                return Err("接管请求已由另一个确认窗口处理".into());
            }
            if !ok && presenter_id.is_empty() && lease_until > now {
                return Err("下载确认窗口仍在处理该请求".into());
            }
            if !ok && !presenter_id.is_empty() && owner != presenter_id {
                return Err("接管请求不属于当前确认窗口".into());
            }
            if let Some(object) = value.as_object_mut() {
                if workbench_from.is_some() {
                    object.insert("presentation".into(), Value::String("workbench".into()));
                    object.insert(
                        "presentation_owner".into(),
                        Value::String("workbench".into()),
                    );
                    object.insert("presentation_lease_until_ms".into(), Value::from(0));
                } else if ok {
                    let next = if owner == presenter_id && presentation == "presenting" {
                        "presented"
                    } else if owner == presenter_id {
                        presentation.as_str()
                    } else {
                        "presenting"
                    };
                    object.insert("presentation".into(), Value::String(next.into()));
                    object.insert(
                        "presentation_owner".into(),
                        Value::String(presenter_id.into()),
                    );
                    object.insert(
                        "presentation_lease_until_ms".into(),
                        Value::from(now.saturating_add(HANDOFF_PRESENTER_LEASE_MS)),
                    );
                } else {
                    object.insert("presentation".into(), Value::String("fallback".into()));
                    object.insert(
                        "presentation_owner".into(),
                        Value::String("workbench".into()),
                    );
                    object.insert("presentation_lease_until_ms".into(), Value::from(0));
                    object.insert("status".into(), Value::String("pending".into()));
                }
            }
            let json = serde_json::to_string(&value)
                .map_err(|error| format!("encode handoff presentation {handoff_id}: {error}"))?;
            let created = value
                .get("created_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let task_id = value.get("task_id").and_then(Value::as_str);
            core.store_mut()
                .save_handoff(&handoff_id, &json, status, task_id, created)?;
            updated = true;
            break;
        }
        if !updated {
            return Err("接管请求不存在或已过期".into());
        }
        if !ok && updated {
            return core.emit(CoreEvent::UiShow {
                surface: "main".into(),
            });
        }
        Ok(Vec::new())
    }

    pub(super) fn persist_handoff_suppression(&self, handoff_id: &str) -> Result<(), String> {
        let offer = self
            .lock()?
            .pending_handoff(handoff_id)
            .ok_or_else(|| "接管请求不存在或已过期".to_string())?;
        let mut host = refresh_url_host(&offer.source_page_url)
            .ok_or("来源网页地址无效，不能保存站点提示规则")?;
        if let Ok(address) = host.parse::<std::net::Ipv6Addr>() {
            // 与浏览器 URL.hostname 的 IPv6 格式保持一致。
            host = format!("[{address}]");
        }
        let kind = serde_json::to_value(offer.resource_kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "file".into());
        let mut core = self.lock()?;
        for encoded in core.store().query_handoffs(Some(handoff_id), None, false)? {
            let Ok(mut value) = serde_json::from_str::<Value>(&encoded) else {
                continue;
            };
            if value.get("id").and_then(Value::as_str) != Some(handoff_id) {
                continue;
            }
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "suppression".into(),
                    serde_json::json!({ "host": host, "kind": kind }),
                );
            }
            let json = serde_json::to_string(&value)
                .map_err(|error| format!("encode handoff suppression {handoff_id}: {error}"))?;
            let created = value
                .get("created_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let task_id = value.get("task_id").and_then(Value::as_str);
            core.store_mut()
                .save_handoff(handoff_id, &json, status, task_id, created)?;
            self.invalidate_settings_cache();
            return Ok(());
        }
        Err("接管请求持久记录不存在".into())
    }
}

pub(super) fn refresh_url_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (_, rest) = trimmed.split_once("://")?;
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
    .trim_matches('.')
    .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

pub(super) fn refresh_registrable_domain(host: &str) -> String {
    let trimmed = host.trim().trim_matches('.');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.parse::<std::net::IpAddr>().is_ok() {
        return trimmed.to_ascii_lowercase();
    }
    let parts: Vec<String> = trimmed
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect();
    if parts.len() <= 2 {
        return parts.join(".");
    }
    let second_level = parts[parts.len() - 2].as_str();
    let top_level = parts[parts.len() - 1].as_str();
    if second_level == "amazonaws"
        && top_level == "com"
        && parts[..parts.len() - 2]
            .iter()
            .any(|label| label == "s3" || label.starts_with("s3-"))
    {
        return parts.join(".");
    }
    let multi_tenant_suffix = matches!(
        (second_level, top_level),
        ("cloudfront", "net")
            | ("amazonaws", "com")
            | ("github", "io")
            | ("r2", "dev")
            | ("azureedge", "net")
            | ("pages", "dev")
            | ("workers", "dev")
            | ("vercel", "app")
            | ("netlify", "app")
    );
    let multipart_tld = top_level.len() == 2
        && matches!(
            second_level,
            "co" | "com" | "net" | "org" | "edu" | "gov" | "ac"
        );
    let keep = if (multi_tenant_suffix || multipart_tld) && parts.len() >= 3 {
        3
    } else {
        2
    };
    let start_label = parts.len() - keep;
    parts[start_label..].join(".")
}

pub(super) fn refresh_same_site_or_host(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let left_domain = refresh_registrable_domain(left);
    let right_domain = refresh_registrable_domain(right);
    left_domain.contains('.') && left_domain == right_domain
}

pub(super) fn refresh_is_compatible_stream_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "mkv"
            | "ts"
            | "m4s"
            | "m3u8"
            | "mpd"
            | "webm"
            | "mov"
            | "m4a"
            | "aac"
            | "mp3"
            | "flac"
    )
}

pub(super) fn refresh_url_basename(url: &str) -> String {
    let without_query = url.trim().split(['?', '#']).next().unwrap_or("");
    let Some((_, rest)) = without_query.split_once("://") else {
        return String::new();
    };
    let Some((_, path)) = rest.split_once('/') else {
        return String::new();
    };
    path.rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("")
        .to_string()
}

pub(super) fn refresh_specific_extension(filename: &str) -> Option<String> {
    let ext = Path::new(filename.trim())
        .extension()
        .and_then(|value| value.to_str())?
        .to_ascii_lowercase();
    if ext.is_empty()
        || matches!(
            ext.as_str(),
            "bin" | "dat" | "tmp" | "part" | "download" | "php" | "asp" | "aspx" | "jsp" | "cgi"
        )
    {
        None
    } else {
        Some(ext)
    }
}

pub(super) fn refresh_is_generic_filename(filename: &str) -> bool {
    let stem = Path::new(filename.trim())
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "" | "download"
            | "file"
            | "index"
            | "master"
            | "playlist"
            | "manifest"
            | "stream"
            | "video"
    )
}
