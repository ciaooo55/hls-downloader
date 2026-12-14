//! HLS / DASH playlist helpers and FFmpeg mux.

mod checkpoint;
mod dash;
#[cfg(test)]
mod harness;
mod hls;
mod identity;
mod merge;
pub(crate) mod preview;
mod retry;
pub(crate) use merge::{
    hls_input_options, locate_ffmpeg, mux_av_with_offset, set_configured_ffmpeg,
};
mod start_time;
mod subtitles;
mod transfer;

// Inputs probed as individual audio/video files must not open nested manifests.
pub(crate) const SINGLE_FILE_DEMUXERS: &str =
    "mov,matroska,avi,flv,mpegts,mpeg,mpegvideo,m4v,h264,hevc,aac,mp3,flac,ogg,wav,asf,ac3,eac3";

const MAX_EXPANDED_MEDIA_BYTES: usize = 32 * 1024 * 1024;

pub(crate) const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;

/// 本地预览清单只引用同目录下的安全文件名；其他一律落到占位名。
pub(crate) fn playlist_leaf(path: &std::path::Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("seg.bin");
    if name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        && !name.contains("..")
    {
        name.to_string()
    } else {
        "seg.bin".into()
    }
}

/// Direct media callers can supply sensitive headers without a stored replay context.
/// Bind them to the initial URL so every nested fetch uses the HTTP engine's origin rules.
pub(crate) fn with_media_headers<R>(
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    run: impl FnOnce() -> R,
) -> R {
    let replay = crate::credentials::scoped_replay_json();
    if !replay.is_empty()
        || !headers
            .keys()
            .any(|name| crate::credentials::sensitive_header_name(name))
    {
        return run();
    }
    let protected: std::collections::BTreeMap<_, _> = headers
        .iter()
        .filter(|(name, _)| crate::credentials::sensitive_header_name(name))
        .collect();
    let context = serde_json::json!({"_task_url": url, "request_headers": protected}).to_string();
    crate::with_replay_json(&context, run)
}

/// An RFC 3339 / ISO 8601 date-time (`2026-12-05T10:00:00.250Z`) as Unix
/// seconds with its fraction, for program date-times and server clocks.
pub(crate) fn parse_rfc3339_seconds(value: &str) -> Option<f64> {
    let value = value.trim();
    let whole = crate::net_policy::parse_rfc3339_epoch(value)? as f64;
    let fraction = match value.split_once('.') {
        Some((_, tail)) => {
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            format!("0.{digits}").parse::<f64>().unwrap_or(0.0)
        }
        None => 0.0,
    };
    Some(whole + fraction)
}

/// RFC 3986 §5.2.4 `remove_dot_segments` on the path component of a URI.
fn remove_dot_segments(path: &str) -> String {
    let mut input = path;
    let mut output = String::with_capacity(path.len());
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("../") {
            input = rest;
        } else if let Some(rest) = input.strip_prefix("./") {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") {
            input = &input[3..];
            if let Some(slash) = output.rfind('/') {
                output.truncate(slash);
            } else {
                output.clear();
            }
        } else if input == "/.." {
            input = "/";
            if let Some(slash) = output.rfind('/') {
                output.truncate(slash);
            } else {
                output.clear();
            }
        } else if input == "." || input == ".." {
            break;
        } else {
            let next_slash = if let Some(after_leading) = input.strip_prefix('/') {
                after_leading.find('/').map(|idx| idx + 1)
            } else {
                input.find('/')
            };
            match next_slash {
                Some(idx) => {
                    output.push_str(&input[..idx]);
                    input = &input[idx..];
                }
                None => {
                    output.push_str(input);
                    break;
                }
            }
        }
    }
    output
}

/// Resolve a playlist/manifest URI against `base`. Absolute schemes other than
/// http(s) (file, javascript, data, skd, …) are dropped so fetch/mux never
/// follow them. Relative paths keep the existing origin/directory join with
/// RFC 3986 §5.2.4 dot-segment normalization.
pub(crate) fn resolve_http_uri(base: &str, reference: &str) -> String {
    let reference = reference.trim().trim_start_matches('\u{feff}');
    if reference.is_empty()
        || reference.contains('\\')
        || reference.chars().any(|ch| ch.is_control())
    {
        return String::new();
    }
    let lower = reference.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return inherit_access_query(base, reference);
    }
    if crate::http_engine::has_absolute_scheme(reference) {
        return String::new();
    }
    if let Some(rest) = reference.strip_prefix("//") {
        let scheme = if base.to_ascii_lowercase().starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let (authority_and_path, suffix) = match rest.find(['?', '#']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let resolved = match authority_and_path.find('/') {
            Some(slash) => {
                let authority = &authority_and_path[..slash];
                let normalized = remove_dot_segments(&authority_and_path[slash..]);
                format!("{scheme}://{authority}{normalized}{suffix}")
            }
            None => format!("{scheme}://{authority_and_path}{suffix}"),
        };
        return inherit_access_query(base, &resolved);
    }
    if reference.starts_with('#') {
        return format!("{}{reference}", base.split('#').next().unwrap_or(base));
    }
    let clean_base = base.split(['?', '#']).next().unwrap_or(base);
    if reference.starts_with('?') {
        if let Some(scheme_end) = clean_base.find("://") {
            let authority_start = scheme_end + 3;
            if let Some(rel_slash) = clean_base[authority_start..].find('/') {
                let origin_end = authority_start + rel_slash;
                let origin = &clean_base[..origin_end];
                let normalized_base = remove_dot_segments(&clean_base[origin_end..]);
                return inherit_access_query(
                    base,
                    &format!("{origin}{normalized_base}{reference}"),
                );
            }
        }
        return inherit_access_query(base, &format!("{clean_base}{reference}"));
    }
    if let Some(scheme_end) = clean_base.find("://") {
        let authority_start = scheme_end + 3;
        let path_start = clean_base[authority_start..]
            .find('/')
            .map(|index| authority_start + index);
        let origin_end = path_start.unwrap_or(clean_base.len());
        let origin = &clean_base[..origin_end];
        let base_path = &clean_base[origin_end..];
        let (ref_path, ref_suffix) = match reference.find(['?', '#']) {
            Some(idx) => (&reference[..idx], &reference[idx..]),
            None => (reference, ""),
        };
        let merged_path = if ref_path.starts_with('/') {
            ref_path.to_string()
        } else if base_path.is_empty() {
            format!("/{ref_path}")
        } else {
            let dir_end = base_path.rfind('/').map_or(0, |idx| idx + 1);
            format!("{}{ref_path}", &base_path[..dir_end])
        };
        let normalized_path = remove_dot_segments(&merged_path);
        return inherit_access_query(base, &format!("{origin}{normalized_path}{ref_suffix}"));
    }
    String::new()
}

fn inherit_access_query(base: &str, resolved: &str) -> String {
    let base_origin = crate::credentials::request_origin(base);
    if base_origin.is_empty() || base_origin != crate::credentials::request_origin(resolved) {
        return resolved.to_string();
    }
    let base_query = url_query(base);
    if base_query.is_empty() {
        return resolved.to_string();
    }
    let child_query = url_query(resolved);
    let child_names: std::collections::BTreeSet<String> = child_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(query_name)
        .collect();
    let base_names: std::collections::BTreeSet<String> = base_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(query_name)
        .collect();
    let terse_signature = base_names.contains("s") && base_names.contains("e");
    let inherited: Vec<&str> = base_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let name = query_name(pair);
            !child_names.contains(&name)
                && (hls_access_query_name(&name)
                    || (terse_signature && matches!(name.as_str(), "s" | "e" | "_t")))
        })
        .collect();
    if inherited.is_empty() {
        return resolved.to_string();
    }
    let (without_fragment, fragment) = resolved.split_once('#').unwrap_or((resolved, ""));
    let separator = if without_fragment.contains('?') {
        "&"
    } else {
        "?"
    };
    let mut next = format!("{without_fragment}{separator}{}", inherited.join("&"));
    if !fragment.is_empty() {
        next.push('#');
        next.push_str(fragment);
    }
    next
}

fn url_query(url: &str) -> &str {
    url.split('#')
        .next()
        .unwrap_or("")
        .split_once('?')
        .map(|(_, tail)| tail)
        .unwrap_or("")
}

fn query_name(pair: &str) -> String {
    pair.split('=')
        .next()
        .unwrap_or("")
        .replace('+', " ")
        .to_ascii_lowercase()
}

fn hls_access_query_name(name: &str) -> bool {
    name.starts_with("x-amz-")
        || matches!(
            name,
            "token"
                | "auth"
                | "authorization"
                | "signature"
                | "sig"
                | "expire"
                | "expires"
                | "expiry"
                | "policy"
                | "key-pair-id"
                | "hdnea"
                | "hmac"
                | "jwt"
                | "session"
                | "sessionid"
                | "access_key"
                | "access-key"
                | "pkey"
                | "psch"
                | "playlisttype"
                | "validfrom"
                | "validto"
                | "ipa"
                | "hdl"
                | "hash"
        )
}

pub(crate) use dash::parse_mpd_document;
pub use dash::{
    audio_choices as dash_audio_choices, download_dash_selected, parse_mpd, representation_choices,
};
pub(crate) fn inspect_hls(
    playlist: hls::Playlist,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    selection: Option<&crate::TaskSpec>,
) -> Result<(crate::ResourceKind, Vec<crate::StreamVariant>), String> {
    let mut choices = hls::variant_choices(&playlist);
    choices.extend(hls::audio_choices(&playlist));
    let media = if playlist.is_master {
        let variant = hls::select_variant_for(
            &playlist,
            selection.map_or(0, |s| s.preferred_bandwidth),
            selection.map_or(0, |s| s.preferred_height),
            selection.map_or("", |s| &s.preferred_variant_id),
        )
        .ok_or("HLS 主清单缺少可用画质")?;
        match hls::load_playlist(&variant.uri, headers, proxy) {
            Ok(media) => media,
            Err(error) if crate::recognize::is_probe_security_error(&error) => return Err(error),
            Err(_) => return Ok((crate::ResourceKind::Hls, choices)),
        }
    } else {
        playlist
    };
    if media.is_master {
        return Err("HLS 变体不支持嵌套主清单".into());
    }
    let kind = if media.end_list {
        crate::ResourceKind::Hls
    } else {
        crate::ResourceKind::Live
    };
    Ok((kind, choices))
}

pub(crate) use hls::download_hls_observed;
pub use hls::{parse_playlist, HlsDownloadOptions};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::resolve_http_uri;

    #[test]
    fn raw_media_secrets_follow_the_original_origin() {
        let headers = std::collections::HashMap::from([("X-Api-Key".into(), "secret".into())]);
        super::with_media_headers("https://entry.test/master", &headers, || {
            let mut request = headers.clone().into_iter().collect();
            let context = crate::credentials::scoped_replay_json();
            crate::credentials::apply_replay_json_for(
                &mut request,
                &context,
                "https://cdn.test/seg",
            );
            assert!(request.is_empty());
            crate::credentials::apply_replay_json_for(
                &mut request,
                &context,
                "https://entry.test/seg",
            );
            assert_eq!(request.get("X-Api-Key").map(String::as_str), Some("secret"));
        });
    }

    #[test]
    fn resolves_children_from_query_bearing_origin_base() {
        assert_eq!(
            resolve_http_uri("https://cdn.example?token=abc", "/seg.ts"),
            "https://cdn.example/seg.ts?token=abc"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.example?token=abc", "seg.ts"),
            "https://cdn.example/seg.ts?token=abc"
        );
    }

    #[test]
    fn fragment_query_is_never_sent_to_child_resources() {
        assert_eq!(
            resolve_http_uri("https://cdn.test/main#tab?token=private", "s.ts"),
            "https://cdn.test/s.ts"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.test/main?part=1#old", "#new"),
            "https://cdn.test/main?part=1#new"
        );
    }

    #[test]
    fn query_only_children_keep_the_base_resource_path() {
        assert_eq!(
            resolve_http_uri("https://cdn.example/live/stream.m3u8?token=abc", "?part=2"),
            "https://cdn.example/live/stream.m3u8?part=2&token=abc"
        );
    }

    #[test]
    fn inherits_terse_signatures_only_as_a_pair() {
        assert_eq!(
            resolve_http_uri("https://cdn.example/master.m3u8?s=sort", "seg.ts"),
            "https://cdn.example/seg.ts"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.example/master.m3u8?e=event", "seg.ts"),
            "https://cdn.example/seg.ts"
        );
        assert_eq!(
            resolve_http_uri(
                "https://cdn.example/master.m3u8?s=abc&e=123&_t=nonce",
                "seg.ts"
            ),
            "https://cdn.example/seg.ts?s=abc&e=123&_t=nonce"
        );
    }

    #[test]
    fn resolve_http_uri_removes_rfc3986_dot_segments_and_preserves_signed_queries() {
        let base = "https://cdn.example/live/room42/sub/master.m3u8?Policy=eyJ_&Signature=A+B%2FC~D-&Key-Pair-Id=K1";
        assert_eq!(
            resolve_http_uri(base, "../video/./seg-01.ts?child=1%2F..%2F2#frag/../end"),
            "https://cdn.example/live/room42/video/seg-01.ts?child=1%2F..%2F2&Policy=eyJ_&Signature=A+B%2FC~D-&Key-Pair-Id=K1#frag/../end"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.example/a/b/c/./../../g", "../d/./e/../f/"),
            "https://cdn.example/d/f/"
        );
        assert_eq!(
            resolve_http_uri(
                "https://cdn.example/a/b/index.m3u8",
                "../../../../../root.ts"
            ),
            "https://cdn.example/root.ts"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.example/a/b/index.m3u8", "."),
            "https://cdn.example/a/b/"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.example/a/b/index.m3u8", ".."),
            "https://cdn.example/a/"
        );
        assert_eq!(
            resolve_http_uri("https://cdn.example/a/b/index.m3u8", "/x/y/../z/."),
            "https://cdn.example/x/z/"
        );
        assert_eq!(
            resolve_http_uri(
                "https://cdn.example/a/b/index.m3u8",
                "//edge.example/p/q/../r.ts?sig=raw+tok=="
            ),
            "https://edge.example/p/r.ts?sig=raw+tok=="
        );
    }
}
