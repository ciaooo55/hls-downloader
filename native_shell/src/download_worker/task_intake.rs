//! Task intake.

use super::*;

impl CoreCoordinator {
    pub(super) fn create_prepared_task_with_explicit(
        &self,
        spec: TaskSpec,
        explicit: &ExplicitTaskSpecOverrides,
        parent_explicit_proxy: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let parent_url = spec.url.clone();
        let mut events = Vec::new();
        for (item, item_ep) in self.expand_create_with_explicit_and_proxy(
            spec,
            explicit,
            parent_explicit_proxy,
            false,
        )? {
            let child_explicit = if item.url == parent_url {
                explicit.headers.clone()
            } else {
                explicit.for_child_headers(&parent_url, &item.url)
            };
            events.extend(self.dispatch_created_for_handoff_with_explicit(
                item,
                None,
                &child_explicit,
                &item_ep,
            )?);
        }
        self.start_next_queued(false)?;
        Ok(events)
    }

    #[cfg(test)]
    pub(super) fn expand_create(&self, spec: TaskSpec) -> Result<Vec<TaskSpec>, String> {
        let explicit = ExplicitTaskSpecOverrides::default();
        let ep = self.uncollapsed_proxy_for_ephemeral_spec(&spec)?;
        self.expand_create_with_explicit_and_proxy(spec, &explicit, &ep, false)
            .map(|items| items.into_iter().map(|(item, _)| item).collect())
    }

    pub(super) fn expand_create_with_explicit_and_proxy(
        &self,
        spec: TaskSpec,
        explicit: &ExplicitTaskSpecOverrides,
        parent_explicit_proxy: &str,
        trust_download_dir: bool,
    ) -> Result<Vec<(TaskSpec, String)>, String> {
        if spec.local_source_path.is_some() {
            return Ok(vec![(spec, String::new())]);
        }
        let (auto, dirs) = {
            let core = self.lock()?;
            (
                core.store().setting_bool("auto_category_dirs", false)?,
                crate::category::parse_category_dirs(
                    &core.store().setting_string("browser_category_dirs", "")?,
                ),
            )
        };
        if let Some(imported) = crate::task_export::import_tasks_from_source(&spec.url)? {
            let settings = self.settings()?;
            let download_dir = settings.download_dir;
            return imported
                .into_iter()
                .map(|mut imported| {
                    reject_path_escape(&imported.download_dir)?;
                    // 导出的绝对目录可能属于另一台电脑；导入不能越过当前下载根目录。
                    if constrain_untrusted_download_dir(&imported.download_dir, &download_dir)
                        .is_err()
                    {
                        imported.download_dir.clear();
                    }
                    if !settings
                        .queue_profiles
                        .iter()
                        .any(|queue| queue.id == imported.queue_id)
                    {
                        imported.queue_id = crate::DEFAULT_QUEUE_ID.into();
                    }
                    imported.allow_duplicate = spec.allow_duplicate;
                    imported.start_paused = spec.start_paused;
                    if !crate::net_policy::url_allowed(&imported.url, &settings.allowed_hosts) {
                        return Err("地址不在允许的域名白名单中".into());
                    }
                    imported.mirrors.retain(|m| {
                        crate::http_engine::http_fetch_url_allowed(m)
                            && crate::net_policy::url_allowed(m, &settings.allowed_hosts)
                    });
                    let (imported, imported_ep) =
                        self.apply_defaults_to_spec_with_explicit_proxy(imported, false)?;
                    Ok((imported, imported_ep))
                })
                .collect();
        }
        let settings = self.settings()?;
        let parent_url = spec.url.clone();
        self.expand_new_sources(spec, parent_explicit_proxy, auto, &dirs)?
            .into_iter()
            .map(|mut child| {
                let child_ep = if child.url != parent_url {
                    let preserved_bilibili_referer = child
                        .headers
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("referer"))
                        .map(|(_, value)| value.clone());
                    child.proxy = explicit.proxy.clone();
                    child.concurrency = explicit.concurrency;
                    child.speed_limit_kib = explicit.speed_limit_kib;
                    child.headers = explicit.for_child_headers(&parent_url, &child.url);
                    if let Some(referer) = preserved_bilibili_referer {
                        if is_bilibili_cdn_host(&parent_url)
                            && is_bilibili_cdn_host(&child.url)
                            && !child
                                .headers
                                .keys()
                                .any(|key| key.eq_ignore_ascii_case("referer"))
                        {
                            child.headers.insert("Referer".into(), referer);
                        }
                    }
                    if child.crawl_resource_key.is_empty() {
                        child.download_dir = explicit.download_dir.clone();
                        child.work_dir = explicit.work_dir.clone();
                    }
                    let (resolved_child, resolved_ep) =
                        self.apply_defaults_to_spec_with_explicit_proxy(child, trust_download_dir)?;
                    child = resolved_child;
                    if child.crawl_resource_key.is_empty() {
                        child.download_dir = crate::category::resolve_category_dir(
                            &child.download_dir,
                            &child.filename,
                            &child.url,
                            child.resource_kind,
                            auto,
                            &dirs,
                        );
                    }
                    resolved_ep
                } else {
                    parent_explicit_proxy.to_string()
                };
                if !crate::net_policy::url_allowed(&child.url, &settings.allowed_hosts) {
                    return Err("地址不在允许的域名白名单中".into());
                }
                child.mirrors.retain(|mirror| {
                    crate::http_engine::http_fetch_url_allowed(mirror)
                        && crate::net_policy::url_allowed(mirror, &settings.allowed_hosts)
                });
                reject_path_escape(&child.download_dir)?;
                if explicit.work_dir.is_empty()
                    && settings.temp_dir.trim().is_empty()
                    && child.crawl_resource_key.is_empty()
                {
                    child.work_dir = child.download_dir.clone();
                }
                reject_path_escape(&child.work_dir)?;
                Ok((child, child_ep))
            })
            .collect()
    }

    pub(super) fn expand_new_sources(
        &self,
        spec: TaskSpec,
        parent_explicit_proxy: &str,
        auto: bool,
        dirs: &crate::category::CategoryDirs,
    ) -> Result<Vec<TaskSpec>, String> {
        if let Some(links) = crate::link_file::expand_source(&spec.url)? {
            let mut specs = Vec::new();
            for url in links.urls {
                if reject_task_url(&url).is_err() {
                    continue;
                }
                if crate::looks_like_metalink(&url) {
                    specs.extend(specs_from_metalink(&url, &spec, auto, dirs)?);
                } else {
                    specs.push(spec_from_url(
                        &spec,
                        &url,
                        &spec.filename,
                        auto,
                        dirs,
                        links.kind,
                    ));
                }
            }
            if specs.is_empty() {
                return Err("本地文件里没有可下载链接".into());
            }
            return Ok(specs);
        }
        if is_importable_local_path(&spec.url) {
            return Err("本地文件不存在或无法导入".into());
        }
        if spec.harvest {
            let (hydrated, replay) = hydrate_replay_headers(&self.core(), spec.clone())?;
            let fetch_headers = hydrated
                .headers
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>();
            let proxy = self.transfer_proxy(&spec.proxy)?;
            let (_, body) = self.with_explicit_network_policy(parent_explicit_proxy, || {
                with_replay_json(&replay, || {
                    crate::http_engine::fetch_bytes_limited(
                        &spec.url,
                        &fetch_headers,
                        &proxy,
                        1024 * 1024,
                    )
                    .map_err(|error| error.to_string())
                })
            })?;
            let text = String::from_utf8_lossy(&body);
            if crate::looks_like_metalink(&text) {
                return specs_from_metalink(&text, &spec, auto, dirs);
            }
            let links = crate::harvest_html(&text, &spec.url);
            if links.is_empty() {
                return Err("页面没有可下载链接".into());
            }
            return Ok(links
                .into_iter()
                .filter(|link| reject_task_url(&link.url).is_ok())
                .map(|link| spec_from_url(&spec, &link.url, &link.filename, auto, dirs, None))
                .collect());
        }
        if crate::looks_like_metalink(&spec.url) {
            return specs_from_metalink(&spec.url, &spec, auto, dirs);
        }
        let lower = spec.url.to_ascii_lowercase();
        if lower.ends_with(".meta4") || lower.ends_with(".metalink") {
            let (hydrated, replay) = hydrate_replay_headers(&self.core(), spec.clone())?;
            let fetch_headers = hydrated
                .headers
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>();
            let proxy = self.transfer_proxy(&spec.proxy)?;
            let (_, body) = self.with_explicit_network_policy(parent_explicit_proxy, || {
                with_replay_json(&replay, || {
                    crate::http_engine::fetch_bytes_limited(
                        &spec.url,
                        &fetch_headers,
                        &proxy,
                        1024 * 1024,
                    )
                    .map_err(|error| error.to_string())
                })
            })?;
            return specs_from_metalink(&String::from_utf8_lossy(&body), &spec, auto, dirs);
        }
        Ok(vec![spec_from_url(
            &spec,
            &spec.url,
            &spec.filename,
            auto,
            dirs,
            None,
        )])
    }

    #[cfg(test)]
    pub(super) fn dispatch_created(&self, spec: TaskSpec) -> Result<Vec<EventEnvelope>, String> {
        self.dispatch_created_for_handoff(spec, None)
    }

    #[cfg(test)]
    pub(super) fn dispatch_created_for_handoff(
        &self,
        spec: TaskSpec,
        expected_handoff_id: Option<&str>,
    ) -> Result<Vec<EventEnvelope>, String> {
        let ep = self.uncollapsed_proxy_for_ephemeral_spec(&spec)?;
        self.dispatch_created_for_handoff_with_explicit(
            spec,
            expected_handoff_id,
            &BTreeMap::new(),
            &ep,
        )
    }

    pub(super) fn dispatch_created_for_handoff_with_explicit(
        &self,
        spec: TaskSpec,
        expected_handoff_id: Option<&str>,
        explicit_headers: &BTreeMap<String, String>,
        explicit_proxy: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let start_paused = spec.start_paused;
        let mut spec = seal_spec_secrets_with_explicit(self, spec, explicit_headers)?;
        let (task_id, status) = {
            let mut core = self.lock()?;
            if let Some(handoff_id) = expected_handoff_id {
                if core.pending_handoff(handoff_id).is_none() {
                    return Err("接管请求不存在或已过期".into());
                }
            }
            let lookup = crate::url_credentials::redact_urls(spec.clone())?;
            let duplicate = if lookup.local_source_path.is_none() && !lookup.allow_duplicate {
                Self::duplicate_of(&core, &lookup)
            } else {
                None
            };
            // Duplicate lookup and durable creation share one lock. Concurrent
            // clients must not both commit after observing an absent task.
            match duplicate {
                Some(duplicate) => {
                    // A reused task keeps its original route. Only an admitted proxy may rotate its password.
                    spec.proxy.clear();
                    core.store().sanitize_urls(spec)?;
                    duplicate
                }
                None => {
                    return core.create_task_with_explicit_proxy(spec, explicit_proxy);
                }
            }
        };
        self.reuse_duplicate(task_id, &status, start_paused)
    }

    pub(super) fn import_curl_command(
        &self,
        command: &str,
        mut spec: TaskSpec,
    ) -> Result<Vec<EventEnvelope>, String> {
        let parsed = crate::parse_curl_command(command)?
            .ok_or_else(|| "输入内容不是 cURL 命令".to_string())?;
        let mut request_headers = parsed.headers;
        merge_headers_case_insensitive(&mut request_headers, spec.headers);
        spec.headers = BTreeMap::new();
        let mut replay = serde_json::Map::new();
        if !parsed.body.is_empty() {
            replay.insert(
                "request_body".into(),
                Value::String(STANDARD.encode(parsed.body.as_bytes())),
            );
        }
        let referer = take_header(&mut request_headers, "referer")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.referer);
        if !referer.is_empty() {
            replay.insert("referer".into(), Value::String(referer));
        }
        let origin = take_header(&mut request_headers, "origin")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.origin);
        if !origin.is_empty() {
            replay.insert("origin".into(), Value::String(origin));
        }
        let cookie = take_header(&mut request_headers, "cookie")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.cookie);
        if !cookie.is_empty() {
            replay.insert("cookie".into(), Value::String(cookie));
        }
        let user_agent = take_header(&mut request_headers, "user-agent")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.user_agent);
        if !user_agent.is_empty() {
            replay.insert("user_agent".into(), Value::String(user_agent));
        }
        if !request_headers.is_empty() {
            replay.insert(
                "request_headers".into(),
                serde_json::to_value(request_headers)
                    .map_err(|error| format!("编码 cURL 请求头失败: {error}"))?,
            );
        }
        let credential_ref = if replay.is_empty() {
            None
        } else {
            let json = Value::Object(replay).to_string();
            let blob = if cfg!(windows) {
                CredentialVault.protect(&json)?
            } else {
                json
            };
            let credential_ref = format!(
                "curl-{:x}-{:x}",
                simple_hash(&parsed.url),
                simple_hash(command)
            );
            self.store_credential(&credential_ref, &blob, "browser_replay")?;
            Some(credential_ref)
        };
        spec.url = parsed.url;
        spec.request_method = parsed.method;
        spec.body_path.clear();
        spec.credential_ref = credential_ref;
        self.dispatch(CoreCommand::CreateTask { spec })
    }
}

impl CoreCoordinator {
    #[cfg(test)]
    pub(super) fn apply_defaults_to_spec(&self, spec: TaskSpec) -> Result<TaskSpec, String> {
        self.apply_defaults_to_spec_inner(spec, false)
    }

    pub(super) fn transfer_proxy(&self, proxy: &str) -> Result<String, String> {
        self.lock()?.store().hydrate_proxy(proxy)
    }

    #[cfg(test)]
    pub(super) fn apply_defaults_to_spec_inner(
        &self,
        spec: TaskSpec,
        trust_download_dir: bool,
    ) -> Result<TaskSpec, String> {
        self.apply_defaults_to_spec_with_explicit_proxy(spec, trust_download_dir)
            .map(|(resolved, _)| resolved)
    }

    pub(super) fn apply_defaults_to_spec_with_explicit_proxy(
        &self,
        mut spec: TaskSpec,
        trust_download_dir: bool,
    ) -> Result<(TaskSpec, String), String> {
        validate_filename(&spec.filename)?;
        spec.url = spec
            .url
            .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
            .to_string();
        let client_dir = spec.download_dir.trim().to_string();
        if spec.local_source_path.is_none() {
            spec = apply_site_rules_to_spec(&self.core(), spec)?;
        }
        let settings = self.settings()?;
        if spec.queue_id.trim().is_empty() {
            spec.queue_id = crate::DEFAULT_QUEUE_ID.into();
        }
        if !settings
            .queue_profiles
            .iter()
            .any(|profile| profile.id == spec.queue_id)
        {
            return Err(format!("任务所属队列不存在: {}", spec.queue_id));
        }
        if !crate::net_policy::schedule_value_valid(&spec.scheduled_start_at)
            || !crate::net_policy::schedule_value_valid(&spec.scheduled_stop_at)
        {
            return Err("任务计划时间必须使用 HH:mm 或 RFC 3339 时间".into());
        }
        if spec.download_dir.trim().is_empty() {
            spec.download_dir = settings.download_dir.clone();
        }
        if client_dir.is_empty() || trust_download_dir {
            reject_path_escape(&spec.download_dir)?;
        } else {
            spec.download_dir =
                constrain_untrusted_download_dir(&client_dir, &settings.download_dir)?;
        }
        if spec.work_dir.trim().is_empty() {
            spec.work_dir = if settings.temp_dir.trim().is_empty() {
                spec.download_dir.clone()
            } else {
                settings.temp_dir.clone()
            };
        } else if !trust_download_dir {
            if settings.temp_dir.trim().is_empty() {
                spec.work_dir =
                    constrain_untrusted_download_dir(&spec.work_dir, &spec.download_dir).or_else(
                        |_| {
                            constrain_untrusted_download_dir(&spec.work_dir, &settings.download_dir)
                        },
                    )?;
            } else {
                spec.work_dir =
                    constrain_untrusted_download_dir(&spec.work_dir, &settings.temp_dir)?;
            }
        }
        reject_path_escape(&spec.work_dir)?;
        if !spec.body_path.trim().is_empty() {
            reject_path_escape(&spec.body_path)?;
            if !Path::new(&spec.body_path).is_file() {
                return Err("请求体文件不存在".into());
            }
        }
        spec.headers
            .retain(|key, value| header_value_allowed(key, value));
        spec.request_method = crate::http_engine::sanitize_http_method(&spec.request_method);
        if !header_value_allowed("ETag", &spec.etag) {
            spec.etag.clear();
        }
        if !header_value_allowed("Last-Modified", &spec.last_modified) {
            spec.last_modified.clear();
        }
        spec.mirrors.retain(|url| {
            crate::http_engine::http_fetch_url_allowed(url)
                && crate::net_policy::url_allowed(url, &settings.allowed_hosts)
        });
        if spec.proxy.trim().eq_ignore_ascii_case("__direct__") {
            spec.proxy = crate::net_policy::DIRECT_PROXY_SENTINEL.into();
        }
        if !crate::net_policy::proxy_route_sentinel(&spec.proxy) && !proxy_url_allowed(&spec.proxy)
        {
            return Err("代理地址无效".into());
        }
        let mut explicit_proxy = spec.proxy.trim().to_string();
        spec.audio_url = spec.audio_url.trim().to_string();
        if let Some(source_path) = spec.local_source_path.as_deref() {
            if spec.resource_kind != crate::ResourceKind::File {
                return Err("本地文件源只能用于普通文件任务".into());
            }
            if !spec.audio_url.is_empty() {
                return Err("本地文件源不支持附加音轨地址".into());
            }
            let path = validate_local_source_path(&spec.url, source_path, spec.expected_size)?;
            spec.local_source_path = Some(path.to_string_lossy().into_owned());
            spec.proxy.clear();
            explicit_proxy.clear();
        } else {
            spec.proxy = crate::net_policy::effective_proxy(
                &settings.proxy_mode,
                &settings.proxy_url,
                &settings.proxy_bypass,
                &spec.url,
                &spec.proxy,
            );
            reject_task_url(&spec.url)?;
            if !is_pre_expansion_container_source(&spec.url)
                && !crate::net_policy::url_allowed(&spec.url, &settings.allowed_hosts)
            {
                return Err("下载地址不在允许的域名范围内".into());
            }
            if !spec.audio_url.is_empty() {
                if !crate::http_engine::remote_resource_url_allowed(&spec.audio_url)
                    || !crate::http_engine::http_fetch_url_allowed(&spec.audio_url)
                {
                    return Err("音轨下载地址无效或不安全".into());
                }
                reject_task_url(&spec.audio_url)?;
                if !crate::net_policy::url_allowed(&spec.audio_url, &settings.allowed_hosts) {
                    return Err("音轨下载地址不在允许的域名范围内".into());
                }
                if spec.resource_kind == crate::ResourceKind::File {
                    spec.expected_size = None;
                    if !spec.filename.trim().is_empty() {
                        spec.filename =
                            hls_client::media_ext::normalize_mp4_filename(&spec.filename);
                    }
                }
            }
            if spec.resource_key.trim().is_empty() {
                spec.resource_key = crate::http_engine::canonical_url_key(&spec.url);
            }
        }
        if spec.concurrency == 0 {
            spec.concurrency = settings.default_concurrency.max(1) as u32;
        }
        if spec.allow_duplicate {
            // caller asked to keep a second copy
        } else if settings.allow_duplicate {
            spec.allow_duplicate = true;
        }
        if !settings.ffmpeg_path.trim().is_empty() {
            validate_helper_executable(&settings.ffmpeg_path, &["ffmpeg", "ffmpeg.exe"])?;
        }
        if !settings.default_user_agent.trim().is_empty()
            && header_value_allowed("User-Agent", &settings.default_user_agent)
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("user-agent"))
        {
            spec.headers
                .insert("User-Agent".into(), settings.default_user_agent);
        }
        if !settings.default_referer.trim().is_empty()
            && header_value_allowed("Referer", &settings.default_referer)
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("referer"))
        {
            spec.headers
                .insert("Referer".into(), settings.default_referer);
        }
        if !settings.default_origin.trim().is_empty()
            && header_value_allowed("Origin", &settings.default_origin)
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("origin"))
        {
            spec.headers
                .insert("Origin".into(), settings.default_origin);
        }
        let trimmed_url = spec.url.trim_start().to_ascii_lowercase();
        let is_http_url = trimmed_url.starts_with("http://") || trimmed_url.starts_with("https://");
        if spec.credential_ref.is_none() && is_http_url && self.default_cookie_configured()? {
            spec.credential_ref = Some(DEFAULT_COOKIE_CREDENTIAL_REF.into());
        }
        Ok((spec, explicit_proxy))
    }

    pub(super) fn duplicate_request_identity_matches(
        incoming: &TaskSpec,
        stored: &TaskSpec,
    ) -> bool {
        let method = |spec: &TaskSpec| {
            crate::http_engine::sanitize_http_method(&spec.request_method).to_ascii_uppercase()
        };
        let safe = |spec: &TaskSpec| {
            spec.credential_ref
                .as_deref()
                .is_none_or(|credential| credential.trim().is_empty())
                && spec.body_path.trim().is_empty()
                && method(spec) != "POST"
                && !spec.headers.keys().any(|name| sensitive_header_name(name))
        };
        let normalized_headers = |spec: &TaskSpec| {
            spec.headers
                .iter()
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        safe(incoming)
            && safe(stored)
            && incoming.resource_kind == stored.resource_kind
            && method(incoming) == method(stored)
            && normalized_headers(incoming) == normalized_headers(stored)
            && incoming.preferred_variant_id == stored.preferred_variant_id
            && incoming.preferred_bandwidth == stored.preferred_bandwidth
            && incoming.preferred_height == stored.preferred_height
            && incoming.preferred_audio == stored.preferred_audio
            && incoming.audio_url == stored.audio_url
    }

    pub(super) fn duplicate_of(core: &PersistentCore, spec: &TaskSpec) -> Option<(String, String)> {
        let without_password = |url: &str| {
            crate::duplicate::canonicalize_url(&hls_client::url_credentials::redact_ftp_passwords(
                url,
            ))
        };
        let want = without_password(&spec.url);
        if want.is_empty() {
            return None;
        }
        for task in core.tasks() {
            if let Some(stored) = core.task_spec(&task.task_id) {
                if without_password(&stored.url) == want
                    && Self::duplicate_request_identity_matches(spec, stored)
                {
                    return Some((task.task_id, task.status));
                }
            }
        }
        None
    }

    pub(super) fn reuse_duplicate(
        &self,
        task_id: String,
        status: &str,
        start_paused: bool,
    ) -> Result<Vec<EventEnvelope>, String> {
        // 先取出 spec 再释放 Core 锁；路径解析与成品存在性检查不在锁内进行。
        let (spec, task) = {
            let core = self.lock()?;
            (
                core.task_spec(&task_id).cloned(),
                core.snapshot(&task_id).cloned(),
            )
        };
        let output_missing = spec
            .and_then(|spec| TaskPaths::for_task(&task_id, &spec).ok())
            .map(|paths| !resolved_snapshot_output(task.as_ref(), &paths).is_file())
            .unwrap_or(true);
        let action = crate::duplicate::suggest_duplicate_action(status, output_missing);
        let (action, message) = match action {
            "resume" | "retry" | "start" if !start_paused => {
                let events = self.dispatch_inner(CoreCommand::TaskAction {
                    task_id: task_id.clone(),
                    action: action.into(),
                })?;
                self.start_next_queued(false)?;
                return Ok(events);
            }
            "open" => ("open", "该文件已下载，可在任务列表中打开"),
            "focus" => ("focus", "该链接已有任务正在进行，可在任务列表中查看进度"),
            "resume" | "retry" | "start" => ("none", "已有相同链接的任务，已保留原状态"),
            _ => ("none", "任务列表中已有相同链接"),
        };
        self.lock()?.emit(CoreEvent::DuplicateOffered {
            task_id,
            action: action.into(),
            output_missing,
            message: message.into(),
        })
    }
}

pub(super) fn materialize_replay_request_body(
    replay_json: &str,
    paths: &TaskPaths,
) -> Result<TemporaryRequestBody, String> {
    if replay_json.trim().is_empty() {
        return Ok(TemporaryRequestBody(None));
    }
    let value: Value =
        serde_json::from_str(replay_json).map_err(|error| format!("请求上下文损坏: {error}"))?;
    let Some(encoded) = value.get("request_body").and_then(Value::as_str) else {
        return Ok(TemporaryRequestBody(None));
    };
    let body = decode_base64_bounded(encoded, MAX_REPLAY_BODY_BYTES)?;
    let path = paths.task_dir().join("request-body.bin");
    fs::write(&path, body).map_err(|error| format!("写入临时请求体失败: {error}"))?;
    Ok(TemporaryRequestBody(Some(path)))
}

pub(super) fn decode_base64_bounded(value: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    if value.len() > max_bytes.div_ceil(3) * 4 + 4 {
        return Err("POST 请求体超过 128 KiB 限制".into());
    }
    let mut output = Vec::with_capacity(value.len() / 4 * 3);
    let mut block = [0u8; 4];
    let mut count = 0usize;
    let mut padded = false;
    for byte in value.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        if padded {
            return Err("POST 请求体 Base64 格式无效".into());
        }
        block[count] = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return Err("POST 请求体 Base64 格式无效".into()),
        };
        count += 1;
        if count != 4 {
            continue;
        }
        if block[0] == 64 || block[1] == 64 || (block[2] == 64 && block[3] != 64) {
            return Err("POST 请求体 Base64 填充无效".into());
        }
        output.push((block[0] << 2) | (block[1] >> 4));
        if block[2] != 64 {
            output.push((block[1] << 4) | (block[2] >> 2));
        }
        if block[3] != 64 {
            output.push((block[2] << 6) | block[3]);
        }
        padded = block[2] == 64 || block[3] == 64;
        count = 0;
        if output.len() > max_bytes {
            return Err("POST 请求体超过 128 KiB 限制".into());
        }
    }
    if count != 0 {
        return Err("POST 请求体 Base64 长度无效".into());
    }
    Ok(output)
}

pub(super) fn specs_from_metalink(
    text: &str,
    template: &TaskSpec,
    auto: bool,
    dirs: &crate::category::CategoryDirs,
) -> Result<Vec<TaskSpec>, String> {
    Ok(crate::parse_metalink(text)?
        .into_iter()
        .map(|file| {
            let mut spec = spec_from_url(template, &file.url, &file.name, auto, dirs, None);
            spec.mirrors = file.mirrors;
            spec.checksum = (!file.checksum.is_empty()).then_some(file.checksum);
            spec.expected_size = (file.size > 0).then_some(file.size);
            spec
        })
        .collect())
}

pub(super) fn spec_from_url(
    template: &TaskSpec,
    url: &str,
    filename: &str,
    auto: bool,
    dirs: &crate::category::CategoryDirs,
    known_kind: Option<crate::ResourceKind>,
) -> TaskSpec {
    let mut spec = template.clone();
    let changed_url = url != template.url;
    spec.url = url.to_string();
    // 已识别的同一资源保留媒体类型；导入/采集出来的新 URL 才重新分类。
    if let Some(kind) = known_kind {
        spec.resource_kind = kind;
    } else if spec.crawl_resource_key.is_empty()
        && (changed_url || spec.resource_kind == crate::ResourceKind::File)
    {
        // 抓站同步按原文件镜像：清单文件也原样保存，不当成流媒体下载。
        spec.resource_kind = if !changed_url && spec.request_method.eq_ignore_ascii_case("GET") {
            match spec
                .mime_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/mpegurl"
                | "audio/x-mpegurl" => crate::ResourceKind::Hls,
                "application/dash+xml" => crate::ResourceKind::Dash,
                _ => crate::classify_url(url),
            }
        } else {
            crate::classify_url(url)
        };
    }
    if changed_url {
        spec.resource_key = crate::http_engine::canonical_url_key(url);
        spec.etag.clear();
        spec.last_modified.clear();
        spec.expected_size = None;
        spec.checksum = None;
        spec.mirrors.clear();
        spec.audio_url.clear();
        spec.local_source_path = None;
    }
    if !filename.trim().is_empty() {
        spec.filename = filename.to_string();
    }
    spec.harvest = false;
    drop_cross_origin_task_secrets(&mut spec, &template.url, url);
    if spec.crawl_resource_key.is_empty() {
        spec.download_dir = crate::category::resolve_category_dir(
            &template.download_dir,
            &spec.filename,
            &spec.url,
            spec.resource_kind,
            auto,
            dirs,
        );
    }
    spec
}

pub(super) fn drop_cross_origin_task_secrets(spec: &mut TaskSpec, from: &str, to: &str) {
    let from_origin = crate::credentials::request_origin(from);
    let to_origin = crate::credentials::request_origin(to);
    if !from_origin.is_empty() && !to_origin.is_empty() && from_origin == to_origin {
        return;
    }
    spec.headers.retain(|key, _| !sensitive_header_name(key));
    if is_bilibili_cdn_host(from)
        && is_bilibili_cdn_host(to)
        && !spec.source_page_url.trim().is_empty()
        && header_value_allowed("Referer", spec.source_page_url.trim())
        && !spec
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("referer"))
    {
        spec.headers
            .insert("Referer".into(), spec.source_page_url.trim().to_string());
    }
    spec.credential_ref = None;
    spec.replay_context_ref = None;
    spec.body_path.clear();
    spec.request_method = "GET".into();
}

pub(super) fn seal_spec_secrets(
    coordinator: &CoreCoordinator,
    spec: TaskSpec,
) -> Result<TaskSpec, String> {
    seal_spec_secrets_with_explicit(coordinator, spec, &BTreeMap::new())
}

pub(super) fn seal_spec_secrets_with_explicit(
    coordinator: &CoreCoordinator,
    mut spec: TaskSpec,
    explicit_headers: &BTreeMap<String, String>,
) -> Result<TaskSpec, String> {
    let sensitive_keys: Vec<String> = spec
        .headers
        .keys()
        .filter(|name| sensitive_header_name(name))
        .cloned()
        .collect();
    let explicit_non_sensitive: serde_json::Map<String, Value> = explicit_headers
        .keys()
        .filter(|name| !sensitive_header_name(name) && !name.eq_ignore_ascii_case("cookie"))
        .filter_map(|name| {
            spec.headers
                .iter()
                .find(|(current, _)| current.eq_ignore_ascii_case(name))
                .map(|(current, value)| (current.clone(), Value::String(value.clone())))
        })
        .collect();
    if sensitive_keys.is_empty()
        && (spec.credential_ref.is_none()
            || spec.credential_ref.as_deref() == Some(DEFAULT_COOKIE_CREDENTIAL_REF)
            || explicit_non_sensitive.is_empty())
    {
        return Ok(spec);
    }
    let mut protected_headers = serde_json::Map::new();
    for key in &sensitive_keys {
        if let Some(value) = spec.headers.remove(key) {
            protected_headers.insert(key.clone(), Value::String(value));
        }
    }
    let new_cookie = protected_headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("cookie"))
        .and_then(|(_, value)| value.as_str())
        .map(str::to_string);
    let mut context = if let Some(credential_ref) = spec.credential_ref.as_deref() {
        let is_default_cookie = credential_ref == DEFAULT_COOKIE_CREDENTIAL_REF;
        match coordinator.load_credential(credential_ref)? {
            None if is_default_cookie || sensitive_keys.is_empty() => {
                if sensitive_keys.is_empty() {
                    return Ok(spec);
                }
                serde_json::Map::new()
            }
            None => return Err("请求凭据不存在，请重新获取站点凭据".to_string()),
            Some(blob) if is_default_cookie && blob.trim().is_empty() => {
                if sensitive_keys.is_empty() {
                    return Ok(spec);
                }
                serde_json::Map::new()
            }
            Some(blob) => {
                let plain = CredentialVault
                    .unprotect(&blob)
                    .map_err(|_| "请求凭据无法解密，请重新获取站点凭据".to_string())?;
                if is_default_cookie && plain.trim().is_empty() {
                    if sensitive_keys.is_empty() {
                        return Ok(spec);
                    }
                    serde_json::Map::new()
                } else {
                    if sensitive_keys.is_empty() {
                        let mut simulated = spec.headers.clone();
                        let bound = crate::credentials::bind_replay_source_url(&plain, &spec.url);
                        apply_replay_json_for(&mut simulated, &bound, &spec.url);
                        let replay_clobbers_explicit =
                            explicit_non_sensitive.iter().any(|(key, expected)| {
                                let want = expected.as_str().unwrap_or("");
                                simulated
                                    .iter()
                                    .find(|(sim_key, _)| sim_key.eq_ignore_ascii_case(key))
                                    .map(|(_, sim_val)| sim_val.as_str())
                                    != Some(want)
                            });
                        if !replay_clobbers_explicit {
                            return Ok(spec);
                        }
                    }
                    serde_json::from_str::<serde_json::Map<String, Value>>(&plain)
                        .map_err(|_| "请求凭据上下文已损坏，请重新获取站点凭据".to_string())?
                }
            }
        }
    } else {
        serde_json::Map::new()
    };
    let mut existing_headers = match context.remove("request_headers") {
        Some(Value::Object(headers)) => headers,
        Some(Value::String(text)) => serde_json::from_str::<serde_json::Map<String, Value>>(&text)
            .map_err(|_| "请求凭据中的请求头已损坏，请重新获取站点凭据".to_string())?,
        None => serde_json::Map::new(),
        _ => return Err("请求凭据中的请求头已损坏，请重新获取站点凭据".into()),
    };
    let mut non_cookie_overrides: serde_json::Map<String, Value> = protected_headers
        .iter()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("cookie"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (key, value) in explicit_non_sensitive {
        non_cookie_overrides.insert(key, value);
    }
    if !protected_headers.is_empty() {
        crate::credentials::merge_protected_headers(&mut existing_headers, protected_headers);
    }
    if !existing_headers.is_empty() || !sensitive_keys.is_empty() {
        context.insert("request_headers".into(), Value::Object(existing_headers));
    }
    if !non_cookie_overrides.is_empty() {
        crate::credentials::overwrite_replay_headers(
            &mut context,
            &spec.url,
            &non_cookie_overrides,
        );
    }
    if let Some(cookie) = new_cookie {
        crate::credentials::overwrite_replay_cookie(&mut context, &spec.url, &cookie);
    }
    let json = Value::Object(context).to_string();
    let blob = if cfg!(windows) {
        CredentialVault.protect(&json)?
    } else {
        json
    };
    let credential_ref = format!("ui-{:x}-{:x}", simple_hash(&spec.url), simple_hash(&blob));
    coordinator.store_credential(&credential_ref, &blob, "browser_replay")?;
    spec.credential_ref = Some(credential_ref);
    Ok(spec)
}

pub(super) fn simple_hash(value: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub(super) fn take_header(headers: &mut BTreeMap<String, String>, name: &str) -> Option<String> {
    let key = headers
        .keys()
        .find(|key| key.eq_ignore_ascii_case(name))
        .cloned()?;
    headers.remove(&key)
}
