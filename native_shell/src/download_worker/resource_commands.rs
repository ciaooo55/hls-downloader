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
            crate::recognize::probe_with_context(url, &headers, &spec.proxy, Some(&spec))
        })
    });
    match result {
        Ok((kind, label, variants)) => coordinator.lock()?.emit(CoreEvent::ProbeResult {
            url: url.to_string(),
            resource_kind: kind,
            label,
            variants,
        }),
        Err(error) => coordinator.lock()?.emit(CoreEvent::Error {
            code: "probe_failed".into(),
            message: error,
        }),
    }
}
