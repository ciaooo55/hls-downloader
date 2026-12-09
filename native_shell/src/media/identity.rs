//! Stable media identity; request URLs retain their original signed query.

pub(crate) fn stable_media_url(uri: &str) -> String {
    let uri = uri.split('#').next().unwrap_or(uri);
    let (left, query) = uri.split_once('?').unwrap_or((uri, ""));
    let origin = crate::http_engine::request_origin(uri);
    let path = if let Some(idx) = left.find("://").filter(|_| !origin.is_empty()) {
        let rest = &left[idx + 3..];
        rest.find('/')
            .map(|at| rest[at..].trim_end_matches('/'))
            .unwrap_or("")
    } else {
        left.trim_end_matches('/')
    };
    let path = if path.is_empty() { "/" } else { path };
    let stable_path = format!("{origin}{path}");
    let mut names = Vec::new();
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        names.push(name.trim().to_ascii_lowercase());
        pairs.push((name.to_string(), value.to_string()));
    }
    let short_sig = names.iter().any(|name| name == "s") && names.iter().any(|name| name == "e");
    let azure_sas = names.iter().any(|name| name == "sv") && names.iter().any(|name| name == "sig");
    let ws_or_tx_sig = names
        .iter()
        .any(|name| matches!(name.as_str(), "wssecret" | "wstime" | "txsecret" | "txtime"));
    let bili_sig = is_bilibili_media_context(&origin, path, &names);
    pairs.retain(|(name, _)| {
        !volatile_query_name(name, short_sig, azure_sas, bili_sig, ws_or_tx_sig)
    });
    pairs.sort_by(|left, right| {
        left.0
            .to_ascii_lowercase()
            .cmp(&right.0.to_ascii_lowercase())
            .then_with(|| left.0.cmp(&right.0))
            .then_with(|| left.1.cmp(&right.1))
    });
    let query = pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    if query.is_empty() {
        stable_path
    } else {
        format!("{stable_path}?{query}")
    }
}

fn is_bilibili_media_context(origin: &str, path: &str, names: &[String]) -> bool {
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = if authority.starts_with('[') {
        authority
            .find(']')
            .map_or(authority, |close| &authority[..=close])
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host)
    }
    .trim()
    .trim_matches('.')
    .to_ascii_lowercase();
    let is_bili_host = ["bilivideo.com", "bilivideo.cn", "hdslb.com", "bilibili.com"]
        .into_iter()
        .any(|domain| {
            host == domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
        || host.contains("upos-");
    if is_bili_host {
        return true;
    }
    let path_lower = path.to_ascii_lowercase();
    if path_lower.contains("/upgcxcode/")
        || path_lower.starts_with("upgcxcode/")
        || path_lower.contains("upos-")
    {
        return true;
    }
    names
        .iter()
        .any(|name| matches!(name.as_str(), "upsig" | "uparams"))
}

fn volatile_query_name(
    name: &str,
    short_sig: bool,
    azure_sas: bool,
    bili_sig: bool,
    ws_or_tx_sig: bool,
) -> bool {
    // Keep live DASH / HLS segment-identifying query parameters (`t`, `ts`,
    // `timestamp`, `time`, standalone `e`, `seq`, `msn`, `part`, `num`,
    // `number`, `segment`, `seg`) intact so `$Time$` / `$Number$` query segments
    // never collide in `live_dash_url_key` or `vod_segment_identity`.
    let name = name.trim().to_ascii_lowercase();
    if name.starts_with("x-amz-")
        || name.starts_with("x-oss-")
        || name.starts_with("x-cos-")
        || name.starts_with("x-goog-")
        || name.starts_with("q-sign-")
    {
        return true;
    }
    if short_sig && matches!(name.as_str(), "s" | "e" | "_t") {
        return true;
    }
    if azure_sas
        && matches!(
            name.as_str(),
            "sv" | "se"
                | "sp"
                | "sr"
                | "st"
                | "spr"
                | "sdd"
                | "skt"
                | "ske"
                | "skoid"
                | "sktid"
                | "skv"
        )
    {
        return true;
    }
    if bili_sig
        && matches!(
            name.as_str(),
            "e" | "trid"
                | "mid"
                | "gen"
                | "os"
                | "og"
                | "platform"
                | "orderid"
                | "logo"
                | "uipk"
                | "nbs"
                | "oi"
                | "mcdnid"
                | "buvid"
                | "key"
        )
    {
        return true;
    }
    if ws_or_tx_sig && name == "key" {
        return true;
    }
    matches!(
        name.as_str(),
        "token"
            | "auth"
            | "auth_key"
            | "authorization"
            | "signature"
            | "sig"
            | "sign"
            | "upsig"
            | "uparams"
            | "expires"
            | "expire"
            | "expiry"
            | "deadline"
            | "exp"
            | "validfrom"
            | "validto"
            | "policy"
            | "key-pair-id"
            | "hdnea"
            | "hdnts"
            | "wssecret"
            | "wstime"
            | "txsecret"
            | "txtime"
            | "ossaccesskeyid"
            | "awsaccesskeyid"
            | "googleaccessid"
            | "security-token"
            | "q-ak"
            | "q-key-time"
            | "q-header-list"
            | "q-url-param-list"
            | "q-signature"
            | "hmac"
            | "jwt"
            | "nonce"
            | "session"
            | "sessionid"
            | "access_key"
            | "access-key"
            | "_hls_msn"
            | "_hls_part"
            | "_hls_skip"
    )
}
