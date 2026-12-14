//! Credential replay scopes owned by the Core.
pub(crate) use crate::http_engine::request_origin;
pub use hls_client::CredentialVault;

pub(crate) fn sensitive_header_name(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    normalized == "cookie"
        || normalized == "authorization"
        || normalized == "proxy-authorization"
        || normalized.contains("token")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("api-key")
        || normalized.contains("apikey")
}

thread_local! {
    static REPLAY_JSON: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

/// Run `f` with replay JSON visible to HTTP fetches on this thread (HLS/DASH hops).
pub fn with_replay_json<R>(json: &str, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                let _ = REPLAY_JSON.try_with(|slot| {
                    slot.replace(previous);
                });
            }
        }
    }
    let previous = REPLAY_JSON.with(|slot| slot.replace(json.to_string()));
    let _restore = Restore(Some(previous));
    f()
}

pub(crate) fn scoped_replay_json() -> String {
    REPLAY_JSON.with(|slot| slot.borrow().clone())
}

pub fn apply_replay_json(headers: &mut std::collections::BTreeMap<String, String>, json: &str) {
    apply_replay_json_for(headers, json, "");
}

/// Merge a Native Messaging / 5.x replay-context JSON into HTTP headers.
/// Cookie and Authorization stay out of TaskSpec until this runs at download time.
/// `request_url` selects `request_contexts[origin]` so CDN cookies are not replaced
/// by page cookies, matching 5.x `build_task_headers`.
/// Within that origin, exact URLs (query included, fragment excluded) override
/// directory identities so audio and video can retain separate request headers.
pub fn apply_replay_json_for(
    headers: &mut std::collections::BTreeMap<String, String>,
    json: &str,
    request_url: &str,
) {
    apply_base_replay(headers, json);
    let cross_origin = replay_targets_other_origin(json, request_url);
    if cross_origin {
        remove_header(headers, "Cookie");
        remove_header(headers, "Authorization");
        remove_header(headers, "Proxy-Authorization");
    }
    apply_scoped_request_context_inner(headers, json, request_url, cross_origin);
}

/// Bind an in-memory replay context to the task URL. Child HLS/DASH requests
/// then inherit credentials only when they stay on that origin.
pub(crate) fn bind_replay_source_url(json: &str, source_url: &str) -> String {
    if request_origin(source_url).is_empty() {
        return json.to_string();
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json) else {
        return json.to_string();
    };
    let Some(object) = value.as_object_mut() else {
        return json.to_string();
    };
    object.insert(
        "_task_url".into(),
        serde_json::Value::String(source_url.into()),
    );
    value.to_string()
}

fn replay_targets_other_origin(json: &str, request_url: &str) -> bool {
    let target = request_origin(request_url);
    if target.is_empty() {
        return false;
    }
    let source = serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|value| value.get("_task_url").and_then(value_as_header_text))
        .map(|url| request_origin(&url))
        .unwrap_or_default();
    !source.is_empty() && source != target
}

fn apply_base_replay(headers: &mut std::collections::BTreeMap<String, String>, json: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    insert_header(headers, "Cookie", value.get("cookie"));
    insert_header(headers, "Referer", value.get("referer"));
    insert_header(headers, "Origin", value.get("origin"));
    insert_header(headers, "User-Agent", value.get("user_agent"));
    merge_header_map(headers, value.get("request_headers"));
}

fn replay_request_header_names(json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut headers = std::collections::BTreeMap::new();
    merge_header_map(&mut headers, value.get("request_headers"));
    if let Some(contexts) = value
        .get("request_contexts")
        .and_then(|contexts| contexts.as_object())
    {
        for scoped in contexts.values() {
            merge_header_map(&mut headers, scoped.get("request_headers"));
            for kind in ["path_contexts", "url_contexts"] {
                if let Some(contexts) = scoped.get(kind).and_then(|v| v.as_object()) {
                    for context in contexts.values() {
                        merge_header_map(&mut headers, context.get("request_headers"));
                    }
                }
            }
        }
    }
    headers.into_keys().collect()
}

fn apply_base_navigation_context(
    headers: &mut std::collections::BTreeMap<String, String>,
    json: &str,
) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    insert_header(headers, "Referer", value.get("referer"));
    insert_header(headers, "Origin", value.get("origin"));
    insert_header(headers, "User-Agent", value.get("user_agent"));
}

/// Apply a scoped replay context at a redirect boundary. The HTTP engine calls
/// this only after proving the redirect changed origin, so replay-controlled
/// custom headers must be cleared even when the redirect returns to `_task_url`.
pub(crate) fn apply_scoped_request_context(
    headers: &mut std::collections::BTreeMap<String, String>,
    json: &str,
    request_url: &str,
) {
    apply_scoped_request_context_inner(headers, json, request_url, true);
}

fn apply_scoped_request_context_inner(
    headers: &mut std::collections::BTreeMap<String, String>,
    json: &str,
    request_url: &str,
    clear_replay_headers: bool,
) {
    if clear_replay_headers {
        for name in replay_request_header_names(json) {
            remove_header(headers, &name);
        }
        apply_base_navigation_context(headers, json);
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    let origin = request_origin(request_url);
    if origin.is_empty() {
        return;
    }
    let Some(scoped) = value
        .get("request_contexts")
        .and_then(|contexts| contexts.get(&origin))
    else {
        return;
    };
    let exact_url = request_url.trim().split('#').next().unwrap_or("");
    let url_context = scoped
        .get("url_contexts")
        .and_then(|contexts| contexts.get(exact_url));
    let request_path = replay_request_path(request_url);
    let path_context = scoped
        .get("path_contexts")
        .and_then(|v| v.as_object())
        .and_then(|paths| {
            paths
                .iter()
                .filter(|(path, _)| {
                    path.starts_with('/')
                        && path.ends_with('/')
                        && request_path.starts_with(path.as_str())
                })
                .max_by_key(|(path, _)| path.len())
                .map(|(_, context)| context)
        });
    let request_context = url_context.or(path_context);
    let scoped_has_headers = scoped.get("request_headers").is_some();
    if request_context.is_some() || scoped_has_headers {
        // 同目录的音视频或同站重定向目标都可能使用不同 Token，
        // 只要目标存在作用域 request_headers 或路径/精确上下文，就先清空旧的重放头。
        for name in replay_request_header_names(json) {
            remove_header(headers, &name);
        }
    } else if !clear_replay_headers {
        // 同源从带 path/url 上下文的地址重定向到无上下文路径时，仍需清除仅属于子路径的头。
        for kind in ["path_contexts", "url_contexts"] {
            if let Some(contexts) = scoped.get(kind).and_then(|v| v.as_object()) {
                for context in contexts.values() {
                    let mut sub_headers = std::collections::BTreeMap::new();
                    merge_header_map(&mut sub_headers, context.get("request_headers"));
                    for name in sub_headers.keys() {
                        remove_header(headers, name);
                    }
                }
            }
        }
        merge_header_map(headers, value.get("request_headers"));
    }
    let identity = request_context.unwrap_or(scoped);
    merge_header_map(headers, identity.get("request_headers"));
    replace_header(headers, "Referer", identity.get("referer"));
    replace_header(headers, "Origin", identity.get("origin"));
    insert_header(headers, "User-Agent", identity.get("user_agent"));
    let scoped_cookie = if let Some(cookies) = scoped.get("cookies").and_then(|v| v.as_array()) {
        replay_cookie_header(cookies, request_url)
    } else {
        // 手动填写和 cURL 导入的 Cookie 没有逐条属性，按整串原样回放。
        scoped
            .get("cookie")
            .and_then(value_as_header_text)
            .unwrap_or_default()
    };
    if scoped_cookie.trim().is_empty() {
        remove_header(headers, "Cookie");
    } else {
        replace_header(
            headers,
            "Cookie",
            Some(&serde_json::Value::String(scoped_cookie)),
        );
    }
}

fn replay_cookie_header(cookies: &[serde_json::Value], request_url: &str) -> String {
    let origin = request_origin(request_url);
    let Some((scheme, authority)) = origin.split_once("://") else {
        return String::new();
    };
    let host = if let Some(literal) = authority.strip_prefix('[') {
        literal.split_once(']').map(|(host, _)| host).unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let path = replay_request_path(request_url);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mut matching = Vec::new();
    for cookie in cookies.iter().take(256) {
        let text = |key| cookie.get(key).and_then(|v| v.as_str()).unwrap_or("");
        let domain = text("domain").trim_start_matches('.').to_ascii_lowercase();
        let domain = if domain.contains(':') {
            let literal = domain
                .strip_prefix('[')
                .and_then(|value| value.strip_suffix(']'))
                .unwrap_or(&domain);
            let Ok(address) = literal.parse::<std::net::Ipv6Addr>() else {
                continue;
            };
            crate::http_engine::ipv6_host(address)
        } else {
            domain
        };
        let cookie_path = text("path");
        let name = text("name");
        let value = text("value");
        let domain_matches = host == domain
            || (cookie.get("hostOnly").and_then(|v| v.as_bool()) == Some(false)
                && host.ends_with(&format!(".{domain}")));
        let path_matches = !cookie_path.is_empty()
            && (path == cookie_path
                || (path.starts_with(cookie_path)
                    && (cookie_path.ends_with('/')
                        || path.as_bytes().get(cookie_path.len()) == Some(&b'/'))));
        if domain.is_empty()
            || !domain_matches
            || !path_matches
            || (cookie.get("secure").and_then(|v| v.as_bool()) == Some(true) && scheme != "https")
            || cookie
                .get("expirationDate")
                .and_then(|v| v.as_f64())
                .is_some_and(|expires| expires <= now)
            || name.contains(['\r', '\n', '\0', ';'])
            || value.contains(['\r', '\n', '\0', ';'])
        {
            continue;
        }
        matching.push((cookie_path.len(), format!("{name}={value}")));
    }
    matching.sort_by_key(|(length, _)| std::cmp::Reverse(*length));
    matching
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>()
        .join("; ")
}

fn replay_request_path(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or("");
    let start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let target = &rest[start..];
    if !target.starts_with('/') {
        return "/";
    }
    target.split(['?', '#']).next().unwrap_or("/")
}

fn header_value_safe(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(|ch| ch.is_control() && ch != '\t')
}

fn insert_header(
    headers: &mut std::collections::BTreeMap<String, String>,
    name: &str,
    value: Option<&serde_json::Value>,
) {
    let Some(text) = value.and_then(value_as_header_text) else {
        return;
    };
    if !header_value_safe(&text) {
        return;
    }
    remove_header(headers, name);
    headers.insert(name.to_string(), text);
}

fn replace_header(
    headers: &mut std::collections::BTreeMap<String, String>,
    name: &str,
    value: Option<&serde_json::Value>,
) {
    remove_header(headers, name);
    insert_header(headers, name, value);
}

fn remove_header(headers: &mut std::collections::BTreeMap<String, String>, name: &str) {
    let keys: Vec<String> = headers
        .keys()
        .filter(|key| key.eq_ignore_ascii_case(name))
        .cloned()
        .collect();
    for key in keys {
        headers.remove(&key);
    }
}

fn value_as_header_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn merge_header_map(
    headers: &mut std::collections::BTreeMap<String, String>,
    value: Option<&serde_json::Value>,
) {
    let Some(value) = value else {
        return;
    };
    let object = match value {
        serde_json::Value::Object(map) => Some(map.clone()),
        serde_json::Value::String(text) => {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text).ok()
        }
        _ => None,
    };
    let Some(object) = object else {
        return;
    };
    for (key, val) in object {
        if !replay_header_name_ok(&key) {
            continue;
        }
        if let Some(text) = value_as_header_text(&val) {
            if header_value_safe(&text) {
                let canonical = canonical_header_name(&key);
                remove_header(headers, &canonical);
                headers.insert(canonical, text);
            }
        }
    }
}

fn is_rfc9110_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn replay_header_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(is_rfc9110_tchar)
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "host"
                | "content-length"
                | "connection"
                | "range"
                | "if-range"
                | "accept-encoding"
                | "transfer-encoding"
                | "te"
                | "upgrade"
                | "trailer"
                | "keep-alive"
                | "proxy-connection"
        )
}

fn canonical_header_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "cookie" => "Cookie".into(),
        "referer" | "referrer" => "Referer".into(),
        "origin" => "Origin".into(),
        "user-agent" => "User-Agent".into(),
        "authorization" => "Authorization".into(),
        _ => name.to_string(),
    }
}

pub(crate) fn merge_protected_headers(
    existing_headers: &mut serde_json::Map<String, serde_json::Value>,
    protected_headers: serde_json::Map<String, serde_json::Value>,
) {
    for (key, value) in protected_headers {
        let stale: Vec<String> = existing_headers
            .keys()
            .filter(|existing| existing.eq_ignore_ascii_case(&key))
            .cloned()
            .collect();
        for old_key in stale {
            existing_headers.remove(&old_key);
        }
        existing_headers.insert(key, value);
    }
}

fn update_cookie_in_json_headers(value: &mut serde_json::Value, cookie: &str) {
    match value {
        serde_json::Value::Object(map) => {
            let stale: Vec<String> = map
                .keys()
                .filter(|key| key.eq_ignore_ascii_case("cookie"))
                .cloned()
                .collect();
            let had_cookie = !stale.is_empty();
            for key in stale {
                map.remove(&key);
            }
            if had_cookie && !cookie.trim().is_empty() {
                map.insert(
                    "Cookie".into(),
                    serde_json::Value::String(cookie.to_string()),
                );
            }
        }
        serde_json::Value::String(text) => {
            if let Ok(mut parsed) =
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text)
            {
                let mut obj = serde_json::Value::Object(std::mem::take(&mut parsed));
                update_cookie_in_json_headers(&mut obj, cookie);
                *text = obj.to_string();
            }
        }
        _ => {}
    }
}

/// Update top-level and matching-origin replay context entries when a new `Cookie`
/// header is sealed onto `spec`, preventing `apply_replay_json_for` from resurrecting
/// stale `cookies` arrays or origin-scoped `cookie` values.
pub(crate) fn overwrite_replay_cookie(
    context: &mut serde_json::Map<String, serde_json::Value>,
    target_url: &str,
    cookie: &str,
) {
    let trimmed = cookie.trim();
    context.remove("cookies");
    if trimmed.is_empty() {
        context.remove("cookie");
    } else {
        context.insert(
            "cookie".into(),
            serde_json::Value::String(trimmed.to_string()),
        );
    }
    if let Some(headers) = context.get_mut("request_headers") {
        update_cookie_in_json_headers(headers, trimmed);
    }
    let origin = request_origin(target_url);
    if origin.is_empty() {
        return;
    }
    let Some(contexts) = context
        .get_mut("request_contexts")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    for (key, scoped_val) in contexts.iter_mut() {
        if key != &origin && !key.eq_ignore_ascii_case(&origin) && request_origin(key) != origin {
            continue;
        }
        let Some(scoped) = scoped_val.as_object_mut() else {
            continue;
        };
        scoped.remove("cookies");
        scoped.insert(
            "cookie".into(),
            serde_json::Value::String(trimmed.to_string()),
        );
        if let Some(headers) = scoped.get_mut("request_headers") {
            update_cookie_in_json_headers(headers, trimmed);
        }
        for sub_kind in ["path_contexts", "url_contexts"] {
            if let Some(sub_map) = scoped
                .get_mut(sub_kind)
                .and_then(serde_json::Value::as_object_mut)
            {
                for sub_ctx in sub_map.values_mut() {
                    if let Some(headers) = sub_ctx
                        .as_object_mut()
                        .and_then(|obj| obj.get_mut("request_headers"))
                    {
                        update_cookie_in_json_headers(headers, trimmed);
                    }
                }
            }
        }
    }
}

fn merge_headers_into_json_slot(
    container: &mut serde_json::Map<String, serde_json::Value>,
    updates: &serde_json::Map<String, serde_json::Value>,
) {
    if updates.is_empty() {
        return;
    }
    match container.get_mut("request_headers") {
        Some(serde_json::Value::Object(map)) => {
            merge_protected_headers(map, updates.clone());
        }
        Some(serde_json::Value::String(text)) => {
            if let Ok(mut parsed) =
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text)
            {
                merge_protected_headers(&mut parsed, updates.clone());
                *text = serde_json::Value::Object(parsed).to_string();
            }
        }
        _ => {
            let mut map = serde_json::Map::new();
            merge_protected_headers(&mut map, updates.clone());
            container.insert("request_headers".into(), serde_json::Value::Object(map));
        }
    }
}

/// Synchronize explicit non-Cookie request headers onto matching-origin
/// `request_contexts`, `path_contexts`, and `url_contexts` so `apply_replay_json_for`
/// and redirect boundary helpers never discard or revert user-provided headers.
pub(crate) fn overwrite_replay_headers(
    context: &mut serde_json::Map<String, serde_json::Value>,
    target_url: &str,
    headers: &serde_json::Map<String, serde_json::Value>,
) {
    let non_cookie: serde_json::Map<String, serde_json::Value> = headers
        .iter()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("cookie"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if non_cookie.is_empty() {
        return;
    }
    merge_headers_into_json_slot(context, &non_cookie);
    for (field, header_name) in [
        ("referer", "referer"),
        ("origin", "origin"),
        ("user_agent", "user-agent"),
    ] {
        if let Some((_, value)) = non_cookie
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(header_name))
        {
            context.insert(field.into(), value.clone());
        }
    }
    let origin = request_origin(target_url);
    if origin.is_empty() {
        return;
    }
    let Some(contexts) = context
        .get_mut("request_contexts")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    for (key, scoped_val) in contexts.iter_mut() {
        if key != &origin && !key.eq_ignore_ascii_case(&origin) && request_origin(key) != origin {
            continue;
        }
        let Some(scoped) = scoped_val.as_object_mut() else {
            continue;
        };
        merge_headers_into_json_slot(scoped, &non_cookie);
        for (field, header_name) in [
            ("referer", "referer"),
            ("origin", "origin"),
            ("user_agent", "user-agent"),
        ] {
            if let Some((_, value)) = non_cookie
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(header_name))
            {
                scoped.insert(field.into(), value.clone());
            }
        }
        for sub_kind in ["path_contexts", "url_contexts"] {
            if let Some(sub_map) = scoped
                .get_mut(sub_kind)
                .and_then(serde_json::Value::as_object_mut)
            {
                for sub_ctx in sub_map.values_mut() {
                    if let Some(sub_obj) = sub_ctx.as_object_mut() {
                        merge_headers_into_json_slot(sub_obj, &non_cookie);
                        for (field, header_name) in [
                            ("referer", "referer"),
                            ("origin", "origin"),
                            ("user_agent", "user-agent"),
                        ] {
                            if let Some((_, value)) = non_cookie
                                .iter()
                                .find(|(key, _)| key.eq_ignore_ascii_case(header_name))
                            {
                                sub_obj.insert(field.into(), value.clone());
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Apply explicit in-memory headers (such as unsaved `TaskEditorWindow` edits during
/// read-only `ProbeUrl`) on top of an already-bound replay JSON without mutating SQLite.
pub(crate) fn apply_explicit_headers_to_replay_json(
    replay_json: &str,
    target_url: &str,
    explicit_headers: &std::collections::BTreeMap<String, String>,
) -> String {
    if replay_json.trim().is_empty() || explicit_headers.is_empty() {
        return replay_json.to_string();
    }
    let Ok(mut context) =
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(replay_json)
    else {
        return replay_json.to_string();
    };
    if let Some((_, cookie)) = explicit_headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("cookie"))
    {
        overwrite_replay_cookie(&mut context, target_url, cookie);
    }
    let non_cookie: serde_json::Map<String, serde_json::Value> = explicit_headers
        .iter()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("cookie"))
        .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
        .collect();
    if !non_cookie.is_empty() {
        overwrite_replay_headers(&mut context, target_url, &non_cookie);
    }
    serde_json::Value::Object(context).to_string()
}

#[cfg(test)]
mod tests;
