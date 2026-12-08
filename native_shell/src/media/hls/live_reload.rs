//! Live reload.

use super::*;

pub(super) fn check_live_control(control: &Path) -> Result<(), String> {
    match read_control(control).as_str() {
        "cancel" => Err("canceled".into()),
        "pause" => Err("paused".into()),
        "finish" => Err("finish".into()),
        _ => Ok(()),
    }
}

pub(super) fn load_live_playlist_with_retry(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    policy: RetryPolicy,
) -> Result<Playlist, String> {
    let mut throttle = crate::net_policy::current_throttle_context().unwrap_or_default();
    if throttle.control.as_os_str().is_empty() && !control.as_os_str().is_empty() {
        throttle.control = control.to_path_buf();
    }
    crate::net_policy::with_throttle_context(Some(throttle), || {
        let mut retry = policy.start();
        loop {
            check_live_control(control)?;
            match load_playlist(url, headers, proxy) {
                Ok(playlist) => {
                    check_live_control(control)?;
                    return Ok(playlist);
                }
                Err(error) => {
                    if matches!(error.as_str(), "paused" | "canceled" | "finish") {
                        if read_control(control) == "cancel" {
                            return Err("canceled".into());
                        }
                        return Err(error);
                    }
                    check_live_control(control)?;
                    if !is_retryable_live_manifest_error(&error) {
                        return Err(error);
                    }
                    let Some(delay) = retry.next_delay() else {
                        return Err(error);
                    };
                    sleep_checked(delay, || check_live_control(control))?;
                }
            }
        }
    })
}

pub(super) fn reload_playlist(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    previous: &Playlist,
    control: &Path,
    policy: RetryPolicy,
) -> Result<Playlist, String> {
    check_live_control(control)?;
    let blocking_url = blocking_reload_url(url, previous);
    let mut throttle = crate::net_policy::current_throttle_context().unwrap_or_default();
    if throttle.control.as_os_str().is_empty() && !control.as_os_str().is_empty() {
        throttle.control = control.to_path_buf();
    }
    crate::net_policy::with_throttle_context(Some(throttle), || {
        let mut retry = policy.start();
        loop {
            check_live_control(control)?;
            let target = if retry.retries() == 0 {
                &blocking_url
            } else {
                url
            };
            let error = match load_playlist(target, headers, proxy) {
                Ok(playlist) => {
                    check_live_control(control)?;
                    if !playlist.segments.is_empty() || playlist.end_list || target == url {
                        return Ok(playlist);
                    }
                    match load_playlist(url, headers, proxy) {
                        Ok(fallback) => {
                            check_live_control(control)?;
                            return Ok(fallback);
                        }
                        Err(error) => error,
                    }
                }
                Err(error) if matches!(error.as_str(), "paused" | "canceled" | "finish") => error,
                Err(_) if target != url => {
                    // Signed CDNs (OSS/COS/S3/Akamai) or WAFs reject appended `_HLS_msn`/`_HLS_part`
                    // parameters with 401/403/404/405 or connection drops. Fall back immediately to
                    // the original signed `url` without sleeping before applying retry/backoff logic.
                    check_live_control(control)?;
                    match load_playlist(url, headers, proxy) {
                        Ok(fallback) => {
                            check_live_control(control)?;
                            return Ok(fallback);
                        }
                        Err(fallback_error) => fallback_error,
                    }
                }
                Err(error) => error,
            };
            if matches!(error.as_str(), "paused" | "canceled" | "finish") {
                if read_control(control) == "cancel" {
                    return Err("canceled".into());
                }
                return Err(error);
            }
            check_live_control(control)?;
            if !is_retryable_live_manifest_error(&error) {
                return Err(error);
            }
            let Some(delay) = retry.next_delay() else {
                return Err(error);
            };
            sleep_checked(delay, || check_live_control(control))?;
        }
    })
}

pub(super) fn playlist_tail(playlist: &Playlist) -> Option<(u64, Option<u64>)> {
    playlist.unfiltered_tail.or_else(|| {
        playlist
            .segments
            .last()
            .map(|segment| (segment.media_sequence, segment.part_index))
    })
}

pub(super) fn tail_position(tail: Option<(u64, Option<u64>)>) -> Option<(u64, u64)> {
    tail.map(|(seq, part)| (seq, part.unwrap_or(u64::MAX)))
}

pub(super) fn blocking_reload_url(url: &str, previous: &Playlist) -> String {
    let (msn, part) = match playlist_tail(previous) {
        Some((seq, Some(part))) => (seq, Some(part.saturating_add(1))),
        Some((seq, None)) => (seq.saturating_add(1), None),
        None => (
            previous
                .media_sequence
                .saturating_add(previous.skipped_segments),
            None,
        ),
    };
    let mut query = vec![("_HLS_msn", msn.to_string())];
    if let Some(part) = part {
        query.push(("_HLS_part", part.to_string()));
    }
    append_query(url, &query)
}

pub(super) fn append_query(url: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() {
        return url.to_string();
    }
    let (without_fragment, fragment) = url.split_once('#').unwrap_or((url, ""));
    let (base, existing) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));
    let names: BTreeSet<&str> = params.iter().map(|(key, _)| *key).collect();
    let mut query = existing
        .split('&')
        .filter(|part| {
            let name = part.split_once('=').map(|(name, _)| name).unwrap_or(part);
            !names.contains(name)
        })
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    query.extend(params.iter().map(|(key, value)| format!("{key}={value}")));
    let suffix = query.join("&");
    let separator = if suffix.is_empty() { "" } else { "?" };
    if fragment.is_empty() {
        format!("{base}{separator}{suffix}")
    } else {
        format!("{base}{separator}{suffix}#{fragment}")
    }
}

pub(super) fn wait_with_control(control: &Path, seconds: f64) -> Result<(), String> {
    let delay = std::time::Duration::from_secs_f64(seconds.max(0.0));
    sleep_checked(delay, || check_live_control(control))
}
