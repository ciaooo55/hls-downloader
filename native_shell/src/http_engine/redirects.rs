//! Redirects.

use super::*;

pub(super) fn fetch_curl_follow(
    job: &Job,
    range: Option<&str>,
) -> Option<Result<FetchResult, EngineError>> {
    curl_exe_for(&job.url)?;
    let replay = job_replay_json(job);
    let mut url = job.url.clone();
    let mut headers = headers_for_request(job, &url);
    let mut hop = job.clone();
    let entry_proxy = resolve_job_proxy(job, &job.url);
    let scope = entry_network_scope(&job.url, &entry_proxy);
    apply_browser_profile(&mut headers);
    for _ in 0..16 {
        hop.url = url.clone();
        hop.proxy = resolve_job_proxy(job, &url);
        hop.headers = headers.clone();
        if let Err(error) = validate_download_destination(&hop, &url) {
            return Some(Err(error));
        }
        if !job.origin_boundary.is_empty()
            && http_origin(&url).as_deref() != Some(job.origin_boundary.as_str())
        {
            return Some(Err(EngineError::Failed(
                "redirect left project origin".into(),
            )));
        }
        let parsed = match parse_http_url(&url) {
            Ok(parsed) => parsed,
            Err(error) => return Some(Err(error)),
        };
        let destinations = match scope
            .destination_for_url(&url, &parsed, &hop.proxy, || check_job_control(&hop))
        {
            Ok(destinations) => destinations,
            Err(error) => return Some(Err(error)),
        };
        let mut fetched = match fetch_via_curl_impersonate(&hop, range, &destinations)? {
            Ok(fetched) => fetched,
            Err(error) => return Some(Err(error)),
        };
        if fetched.status == 403 {
            if let Some(stripped) = strip_stale_cloudflare_cookies(&headers) {
                drop(fetched);
                headers = stripped;
                hop.headers = headers.clone();
                fetched = match fetch_via_curl_impersonate(&hop, range, &destinations)? {
                    Ok(fetched) => fetched,
                    Err(error) => return Some(Err(error)),
                };
            }
        }
        if matches!(fetched.status, 301 | 302 | 303 | 307 | 308) {
            let next = match fetched.location.clone() {
                Some(location) => resolve_location(&parsed, &location),
                None => return Some(Err(EngineError::Failed("redirect without Location".into()))),
            };
            if !http_fetch_url_allowed(&next) {
                return Some(Err(EngineError::Failed(
                    "invalid or insecure redirect".into(),
                )));
            }
            let status = fetched.status;
            drop(fetched);
            drop_cross_origin_secrets(&mut headers, &replay, &url, &next);
            apply_redirect_method(&mut hop, request_method(job), status, &mut headers);
            url = next;
            continue;
        }
        return Some(Ok(fetched));
    }
    Some(Err(EngineError::Failed("too many redirects".into())))
}

pub(super) fn fetch_follow(job: &Job, range: Option<&str>) -> Result<FetchResult, EngineError> {
    fetch_follow_restricted(job, range, None, None)
}

pub(super) fn fetch_follow_restricted(
    job: &Job,
    range: Option<&str>,
    origin: Option<&str>,
    request_url: Option<&str>,
) -> Result<FetchResult, EngineError> {
    let mut url = request_url.unwrap_or(&job.url).to_string();
    let entry_proxy = resolve_job_proxy(job, &job.url);
    let scope = entry_network_scope(&job.url, &entry_proxy);
    let replay = job_replay_json(job);
    let mut headers = headers_for_request(job, &job.url);
    if http_origin(&job.url) != http_origin(&url) {
        drop_cross_origin_secrets(&mut headers, &replay, &job.url, &url);
    }
    let mut hop = job.clone();
    for _ in 0..16 {
        hop.url = url.clone();
        hop.proxy = resolve_job_proxy(job, &url);
        validate_download_destination(&hop, &url)?;
        if [origin.unwrap_or_default(), job.origin_boundary.as_str()]
            .into_iter()
            .any(|boundary| !boundary.is_empty() && http_origin(&url).as_deref() != Some(boundary))
        {
            return Err(EngineError::Failed("redirect left project origin".into()));
        }
        let parsed = parse_http_url(&url)?;
        let destinations =
            scope.destination_for_url(&url, &parsed, &hop.proxy, || check_job_control(&hop))?;
        let request = |headers: &HashMap<String, String>| {
            let mut hop = hop.clone();
            hop.headers = headers.clone();
            if proxy_needs_curl(&hop.proxy) {
                return fetch_via_curl_impersonate(&hop, range, &destinations).unwrap_or_else(
                    || {
                        Err(EngineError::Failed(
                            "代理认证或 SOCKS 路由需要 curl 传输".into(),
                        ))
                    },
                );
            }
            if parsed.https || !matches!(proxy_route(&hop.proxy)?, ProxyRoute::Direct) {
                #[cfg(windows)]
                {
                    return winhttp::get(&hop, &url, range, &destinations);
                }
                #[cfg(not(windows))]
                {
                    return Err(EngineError::Failed("https/proxy needs WinHTTP".into()));
                }
            }
            http_get(&hop, &parsed, range, &destinations)
        };
        let mut fetched = request(&headers)?;
        // 修正当前响应对应的 Cookie；不能重新重放上下文而把刚移除的值加回来。
        if fetched.status == 403 {
            if let Some(stripped) = strip_stale_cloudflare_cookies(&headers) {
                drop(fetched);
                headers = stripped;
                fetched = request(&headers)?;
            }
        }
        if matches!(fetched.status, 301 | 302 | 303 | 307 | 308) {
            let next = fetched
                .location
                .clone()
                .ok_or_else(|| EngineError::Failed("redirect without Location".into()))?;
            let next = resolve_location(&parsed, &next);
            if !http_fetch_url_allowed(&next) {
                return Err(EngineError::Failed("invalid or insecure redirect".into()));
            }
            let status = fetched.status;
            drop(fetched);
            drop_cross_origin_secrets(&mut headers, &replay, &url, &next);
            apply_redirect_method(&mut hop, request_method(job), status, &mut headers);
            url = next;
            continue;
        }
        return Ok(fetched);
    }
    Err(EngineError::Failed("too many redirects".into()))
}

pub(crate) fn http_origin(url: &str) -> Option<String> {
    let parsed = parse_http_url(url).ok()?;
    Some(format!(
        "{}://{}:{}",
        if parsed.https { "https" } else { "http" },
        uri_host(&parsed.host).to_ascii_lowercase(),
        parsed.port
    ))
}

pub(crate) fn same_http_resource(first: &str, second: &str) -> bool {
    let (Ok(first), Ok(second)) = (parse_http_url(first), parse_http_url(second)) else {
        return false;
    };
    first.https == second.https
        && first.host.eq_ignore_ascii_case(&second.host)
        && first.port == second.port
        && first.path == second.path
}

pub(crate) fn request_origin(url: &str) -> String {
    let Ok(parsed) = parse_http_url(url) else {
        return String::new();
    };
    format!(
        "{}://{}",
        if parsed.https { "https" } else { "http" },
        host_header(&parsed).to_ascii_lowercase()
    )
}

pub(super) fn apply_redirect_method(
    job: &mut Job,
    original_method: &str,
    status: u16,
    headers: &mut HashMap<String, String>,
) {
    let method = request_method(job);
    if (status == 303 && method != "HEAD") || (matches!(status, 301 | 302) && method == "POST") {
        job.method = "GET".into();
        job.body_path.clear();
    }
    // 后续跳转可能重新应用原请求上下文，不能把已丢弃的 POST 正文头加回 GET。
    if original_method == "POST" && request_method(job) == "GET" {
        headers.retain(|key, _| {
            !matches!(
                key.to_ascii_lowercase().as_str(),
                "content-encoding"
                    | "content-language"
                    | "content-location"
                    | "content-type"
                    | "content-length"
                    | "digest"
                    | "last-modified"
            )
        });
    }
}

pub(super) fn job_replay_json(job: &Job) -> String {
    let replay = if !job.replay_json.trim().is_empty() {
        job.replay_json.clone()
    } else {
        crate::credentials::scoped_replay_json()
    };
    if replay.is_empty() {
        return replay;
    }
    let Ok(serde_json::Value::Object(mut object)) = serde_json::from_str(&replay) else {
        return replay;
    };
    if object
        .get("_task_url")
        .and_then(|v| v.as_str())
        .is_none_or(str::is_empty)
    {
        object.insert("_task_url".into(), job.url.clone().into());
        return serde_json::Value::Object(object).to_string();
    }
    replay
}

pub(super) fn headers_for_request(job: &Job, url: &str) -> HashMap<String, String> {
    let mut map: std::collections::BTreeMap<String, String> = job
        .headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let json = job_replay_json(job);
    if !json.trim().is_empty() {
        crate::apply_replay_json_for(&mut map, &json, url);
    }
    map.into_iter().collect()
}

pub(super) fn drop_cross_origin_secrets(
    headers: &mut HashMap<String, String>,
    replay: &str,
    from: &str,
    to: &str,
) {
    let from_origin = crate::credentials::request_origin(from);
    let to_origin = crate::credentials::request_origin(to);
    if !from_origin.is_empty() && from_origin == to_origin {
        if !replay.trim().is_empty() {
            let mut map = headers
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            // 同域重定向也可能从入口跳到另一个 Cookie Path。
            crate::apply_replay_json_for(&mut map, replay, to);
            *headers = map.into_iter().collect();
        }
        return;
    }
    headers.retain(|key, _| !crate::credentials::sensitive_header_name(key));
    if replay.trim().is_empty() || to_origin.is_empty() {
        return;
    }
    let mut map: std::collections::BTreeMap<String, String> = headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    crate::credentials::apply_scoped_request_context(&mut map, replay, to);
    *headers = map.into_iter().collect();
}
