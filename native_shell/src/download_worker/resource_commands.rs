//! Resource commands.

use super::*;

pub(super) fn probe_command(
    coordinator: &CoreCoordinator,
    url: &str,
    spec: Option<&TaskSpec>,
) -> Result<Vec<EventEnvelope>, String> {
    reject_task_url(url)?;
    let mut spec = spec.cloned().unwrap_or_default();
    spec.url = url.to_string();
    // Read-only URL probing never writes to disk; ignore editor target paths so
    // custom folders outside the default download root do not trip untrusted-dir guards.
    spec.download_dir.clear();
    spec.work_dir.clear();
    spec.filename.clear();
    spec.body_path.clear();
    let explicit_headers: BTreeMap<String, String> = spec
        .headers
        .iter()
        .filter(|(key, value)| header_value_allowed(key, value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let (spec, explicit_proxy) =
        coordinator.apply_defaults_to_spec_with_explicit_proxy(spec, false)?;
    let (mut spec, replay) = hydrate_replay_headers(&coordinator.core, spec)?;
    for (key, value) in &explicit_headers {
        let stale: Vec<String> = spec
            .headers
            .keys()
            .filter(|existing| existing.eq_ignore_ascii_case(key))
            .cloned()
            .collect();
        for old_key in stale {
            spec.headers.remove(&old_key);
        }
        spec.headers.insert(key.clone(), value.clone());
    }
    let replay =
        crate::credentials::apply_explicit_headers_to_replay_json(&replay, url, &explicit_headers);
    let headers = std::mem::take(&mut spec.headers).into_iter().collect();
    let result = coordinator.with_explicit_network_policy(&explicit_proxy, || {
        with_replay_json(&replay, || {
            crate::recognize::probe_with_harvest_context(url, &headers, &spec.proxy, Some(&spec))
        })
    });
    match result {
        Ok((kind, label, variants, harvest)) => {
            let mut events = coordinator.lock()?.emit(CoreEvent::ProbeResult {
                url: url.to_string(),
                resource_kind: kind,
                label: label.clone(),
                variants,
            })?;
            if !harvest.is_empty() {
                let min = coordinator
                    .settings()
                    .map(|item| item.harvest_minimum_bytes)
                    .unwrap_or(0);
                events.extend(
                    coordinator.lock()?.emit(CoreEvent::HarvestResult {
                        url: url.to_string(),
                        links: harvest
                            .into_iter()
                            .filter(|link| min == 0 || link.size_hint == 0 || link.size_hint >= min)
                            .map(|link| crate::HarvestCandidate {
                                url: link.url,
                                filename: link.filename,
                                extension: link.extension,
                                category: link.category,
                                size: link.size_hint,
                            })
                            .collect(),
                    })?,
                );
            }
            Ok(events)
        }
        Err(error) => coordinator.lock()?.emit(CoreEvent::Error {
            code: "probe_failed".into(),
            message: error,
        }),
    }
}

pub(super) fn harvest_page(
    coordinator: &CoreCoordinator,
    url: &str,
    referer: &str,
    probe_urls: &[String],
) -> Result<Vec<EventEnvelope>, String> {
    reject_task_url(url)?;
    let mut headers = std::collections::HashMap::new();
    if !referer.trim().is_empty() {
        reject_task_url(referer)?;
        headers.insert("Referer".into(), referer.trim().to_string());
    }
    let settings = coordinator.settings()?;
    if !crate::net_policy::url_allowed(url, &settings.allowed_hosts) {
        return Err("下载地址不在允许的域名范围内".into());
    }
    if !probe_urls.is_empty() {
        if probe_urls.len() > 100 {
            return Err("一次最多读取 100 个链接的大小".into());
        }
        let links = coordinator.with_explicit_network_policy("", || {
            let mut links = Vec::new();
            for candidate in probe_urls {
                let candidate = candidate.trim();
                if !candidate.starts_with("http://") && !candidate.starts_with("https://") {
                    continue;
                }
                if reject_task_url(candidate).is_err()
                    || !crate::net_policy::url_allowed(candidate, &settings.allowed_hosts)
                {
                    continue;
                }
                let job = crate::http_engine::Job {
                    url: candidate.to_string(),
                    headers: headers.clone(),
                    // 大小探测没有成品，留空以跳过下载后缀元数据落盘。
                    output: PathBuf::new(),
                    connections: 1,
                    chunk_bytes: 1024 * 1024,
                    total: 0,
                    sequential: true,
                    resume_from: 0,
                    proxy: coordinator.transfer_proxy(&settings_proxy(&settings, candidate))?,
                    resource_key: candidate.to_string(),
                    etag: String::new(),
                    last_modified: String::new(),
                    control: PathBuf::new(),
                    progress: PathBuf::new(),
                    method: "GET".into(),
                    body_path: PathBuf::new(),
                    mirrors: Vec::new(),
                    replay_json: String::new(),
                    curl_body_limit: None,
                    range_stop: None,
                    installer_download: false,
                    origin_boundary: String::new(),
                };
                let size = crate::http_engine::probe_resource(&job)
                    .ok()
                    .and_then(|probe| probe.total)
                    .unwrap_or(0);
                links.push(crate::HarvestCandidate {
                    url: candidate.to_string(),
                    size,
                    ..Default::default()
                });
            }
            Ok(links)
        })?;
        return coordinator.lock()?.emit(CoreEvent::HarvestProbeResult {
            url: url.to_string(),
            links,
        });
    }
    let proxy = coordinator.transfer_proxy(&settings_proxy(&settings, url))?;
    let (_, _, _, harvest) = coordinator.with_explicit_network_policy("", || {
        crate::recognize::probe_with_harvest_context(url, &headers, &proxy, None)
    })?;
    coordinator.lock()?.emit(CoreEvent::HarvestResult {
        url: url.to_string(),
        links: harvest
            .into_iter()
            .map(|link| crate::HarvestCandidate {
                url: link.url,
                filename: link.filename,
                extension: link.extension,
                category: link.category,
                size: link.size_hint,
            })
            .collect(),
    })
}
