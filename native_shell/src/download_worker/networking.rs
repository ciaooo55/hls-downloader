//! Networking.

use super::*;

impl CoreCoordinator {
    pub(crate) fn metadata_spec(&self, url: &str) -> Result<TaskSpec, String> {
        self.metadata_spec_with_explicit_proxy(url)
            .map(|(spec, _)| spec)
    }

    pub(crate) fn metadata_spec_with_explicit_proxy(
        &self,
        url: &str,
    ) -> Result<(TaskSpec, String), String> {
        self.apply_defaults_to_spec_with_explicit_proxy(
            TaskSpec {
                url: url.into(),
                ..TaskSpec::default()
            },
            false,
        )
    }

    pub(crate) fn with_explicit_network_policy<T>(
        &self,
        explicit_spec_proxy: &str,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let policy = network_policy_for_explicit(&self.core, explicit_spec_proxy)?;
        crate::net_policy::with_network_policy(Some(policy), work)
    }

    pub(super) fn uncollapsed_proxy_for_ephemeral_spec(
        &self,
        spec: &TaskSpec,
    ) -> Result<String, String> {
        if spec.local_source_path.is_some() {
            return Ok(String::new());
        }
        let guard = self.lock()?;
        let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
        let raw_proxy_url = guard.store().setting_string("proxy_url", "")?;
        let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
        let raw_site_rules = guard.store().setting_string("site_rules", "")?;
        Ok(infer_uncollapsed_spec_proxy(
            &spec.url,
            &spec.proxy,
            &proxy_mode,
            &raw_proxy_url,
            &proxy_bypass,
            &raw_site_rules,
        ))
    }

    pub(crate) fn read_metadata(
        &self,
        spec: TaskSpec,
        range: Option<&str>,
        limit: u64,
        origin: Option<&str>,
    ) -> Result<crate::http_engine::MetadataResponse, String> {
        let explicit_proxy = self.uncollapsed_proxy_for_ephemeral_spec(&spec)?;
        let (spec, replay) = hydrate_replay_headers(&self.core(), spec)?;
        self.with_explicit_network_policy(&explicit_proxy, || {
            with_replay_json(&replay, || {
                crate::http_engine::read_metadata(&spec, range, limit, origin)
            })
        })
    }
}

pub(super) fn site_rule_proxy_for_url(raw_site_rules: &str, url: &str) -> String {
    let rules = crate::parse_site_rules(raw_site_rules);
    let Some(rule) = crate::site_rules::matching_rule(&rules, url) else {
        return String::new();
    };
    site_rule_proxy(rule)
}

fn site_rule_proxy(rule: &crate::SiteRule) -> String {
    match rule.proxy_mode.as_str() {
        "direct" => crate::net_policy::DIRECT_PROXY_SENTINEL.into(),
        "system" => crate::net_policy::SYSTEM_PROXY_SENTINEL.into(),
        "manual" if !rule.proxy.trim().is_empty() => rule.proxy.trim().to_string(),
        "manual" => crate::net_policy::INVALID_MANUAL_PROXY.into(),
        _ => String::new(),
    }
}

pub(super) fn infer_uncollapsed_spec_proxy(
    url: &str,
    spec_proxy: &str,
    proxy_mode: &str,
    raw_proxy_url: &str,
    proxy_bypass: &str,
    raw_site_rules: &str,
) -> String {
    let rule_ep = site_rule_proxy_for_url(raw_site_rules, url);
    let trimmed = spec_proxy.trim();
    if trimmed.is_empty() {
        return rule_ep;
    }
    if !rule_ep.is_empty() && trimmed == rule_ep {
        return rule_ep;
    }
    if trimmed == crate::net_policy::DIRECT_PROXY_SENTINEL
        && crate::net_policy::url_bypassed(url, proxy_bypass)
    {
        return String::new();
    }
    if trimmed == crate::net_policy::SYSTEM_PROXY_SENTINEL
        && proxy_mode.trim().eq_ignore_ascii_case("system")
    {
        return String::new();
    }
    if proxy_mode.trim().eq_ignore_ascii_case("manual")
        && !raw_proxy_url.trim().is_empty()
        && trimmed == raw_proxy_url.trim()
    {
        return String::new();
    }
    trimmed.to_string()
}

pub(crate) fn network_policy_for_explicit(
    core: &Arc<Mutex<PersistentCore>>,
    explicit_spec_proxy: &str,
) -> Result<crate::net_policy::NetworkPolicyContext, String> {
    let guard = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    let allowed_hosts = guard.store().setting_string("allowed_hosts", "")?;
    let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
    let raw_proxy_url = guard.store().setting_string("proxy_url", "")?;
    let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
    let proxy_url = guard.store().hydrate_proxy(&raw_proxy_url)?;
    let spec_proxy = guard.store().hydrate_proxy(explicit_spec_proxy)?;
    Ok(crate::net_policy::NetworkPolicyContext {
        allowed_hosts,
        proxy_mode,
        proxy_url,
        proxy_bypass,
        spec_proxy,
    })
}

pub(super) fn task_network_policy_context(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<crate::net_policy::NetworkPolicyContext, String> {
    let guard = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    let allowed_hosts = guard.store().setting_string("allowed_hosts", "")?;
    let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
    let raw_proxy_url = guard.store().setting_string("proxy_url", "")?;
    let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
    let raw_site_rules = guard.store().setting_string("site_rules", "")?;
    let raw_spec_proxy = match guard.task_explicit_proxy(task_id)? {
        Some(stored) if !stored.trim().is_empty() => stored,
        Some(_) => site_rule_proxy_for_url(&raw_site_rules, &spec.url),
        None => infer_uncollapsed_spec_proxy(
            &spec.url,
            &spec.proxy,
            &proxy_mode,
            &raw_proxy_url,
            &proxy_bypass,
            &raw_site_rules,
        ),
    };
    let proxy_url = guard.store().hydrate_proxy(&raw_proxy_url)?;
    let spec_proxy = guard.store().hydrate_proxy(&raw_spec_proxy)?;
    Ok(crate::net_policy::NetworkPolicyContext {
        allowed_hosts,
        proxy_mode,
        proxy_url,
        proxy_bypass,
        spec_proxy,
    })
}

pub(super) fn apply_site_rules_to_spec(
    core: &Arc<Mutex<PersistentCore>>,
    mut spec: TaskSpec,
) -> Result<TaskSpec, String> {
    let raw = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .store()
        .setting_string("site_rules", "")?;
    if let Some(rule) = crate::site_rules::matching_rule(&crate::parse_site_rules(&raw), &spec.url)
    {
        if spec.speed_limit_kib == 0 && rule.speed_limit_kib > 0 {
            spec.speed_limit_kib = rule.speed_limit_kib;
        }
        if spec.concurrency == 0 && rule.concurrency > 0 {
            spec.concurrency = rule.concurrency;
        }
        if spec.proxy.trim().is_empty() {
            spec.proxy = site_rule_proxy(rule);
        }
        if !rule.download_dir.trim().is_empty() && spec.download_dir.trim().is_empty() {
            spec.download_dir = rule.download_dir.clone();
        }
        if !rule.user_agent.trim().is_empty()
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("user-agent"))
        {
            spec.headers
                .insert("User-Agent".into(), rule.user_agent.clone());
        }
        if !rule.referer.trim().is_empty()
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("referer"))
        {
            spec.headers.insert("Referer".into(), rule.referer.clone());
        }
        if !rule.origin.trim().is_empty()
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("origin"))
        {
            spec.headers.insert("Origin".into(), rule.origin.clone());
        }
        if spec.credential_ref.is_none() && !rule.credential_ref.trim().is_empty() {
            spec.credential_ref = Some(rule.credential_ref.clone());
        }
    }
    Ok(spec)
}

pub(crate) fn task_throttle_context(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<crate::net_policy::ThrottleContext, String> {
    // 路径解析可能 canonicalize 本地源文件，放在取 Core 锁之前。
    let control = TaskPaths::for_task(task_id, spec)?.control;
    let core = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    let configured_global = core.store().setting_u64("download_speed_limit_kib", 0)?;
    let speed_limit_enabled = core
        .store()
        .setting_bool("download_speed_limit_enabled", configured_global > 0)?;
    let global =
        crate::net_policy::effective_global_speed_limit_kib(configured_global, speed_limit_enabled);
    let schedule_enabled = core
        .store()
        .setting_bool("download_speed_schedule_enabled", false)?;
    let schedule_start = core
        .store()
        .setting_string("download_speed_schedule_start", "22:00")?;
    let schedule_end = core
        .store()
        .setting_string("download_speed_schedule_end", "08:00")?;
    let schedule_limit_kib = core.store().setting_u64("download_speed_schedule_kib", 0)?;
    let profile = load_queue_profiles(core.store())?
        .into_iter()
        .find(|profile| profile.id == spec.queue_id)
        .ok_or_else(|| format!("任务所属队列不存在: {}", spec.queue_id))?;
    Ok(crate::net_policy::ThrottleContext {
        global_limit_kib: global,
        schedule_enabled,
        schedule_start,
        schedule_end,
        schedule_limit_kib,
        hourly_quota_mib: core.store().setting_u64("download_hourly_quota_mib", 0)?,
        queue_id: profile.id,
        queue_limit_kib: profile.speed_limit_kib,
        task_id: task_id.to_string(),
        task_limit_kib: u64::from(spec.speed_limit_kib),
        control,
    })
}
