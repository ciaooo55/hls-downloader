//! Identity-safe HTTP mirrors. An empty list is a no-op.

use crate::http_engine::{compare_validators, ValidatorMatch, Validators};

const MAX_MIRRORS: usize = 16;
const MAX_MIRROR_URL_LENGTH: usize = 8192;

pub fn canonical_http_url(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return String::new();
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return String::new();
    }
    let rest = rest.split_once('#').map(|(keep, _)| keep).unwrap_or(rest);
    let boundary = rest
        .char_indices()
        .find(|(_, ch)| matches!(ch, '/' | '?'))
        .map(|(index, _)| index)
        .unwrap_or(rest.len());
    let (authority, path_query) = rest.split_at(boundary);
    let (userinfo, host_port) = authority
        .rfind('@')
        .map_or(("", authority), |at| authority.split_at(at + 1));
    let host_port = host_port.trim_end_matches('.').to_ascii_lowercase();
    if host_port.is_empty() {
        return String::new();
    }
    let slash = if path_query.starts_with('/') { "" } else { "/" };
    format!("{scheme}://{userinfo}{host_port}{slash}{path_query}")
}

pub fn normalize_mirror_urls(primary: &str, mirrors: &[String]) -> Vec<String> {
    let primary_key = canonical_http_url(primary);
    let mut seen = std::collections::BTreeSet::from([primary_key]);
    let mut result = Vec::new();
    for raw in mirrors {
        let url = raw.trim();
        if url.is_empty()
            || url.starts_with('#')
            || url.len() > MAX_MIRROR_URL_LENGTH
            || url.chars().any(char::is_control)
        {
            continue;
        }
        let key = canonical_http_url(url);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        result.push(url.to_string());
        if result.len() >= MAX_MIRRORS {
            break;
        }
    }
    result
}

/// How far a mirror's probe proves it serves the primary's entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorIdentity {
    Mismatch,
    /// Only equal known lengths: usable for a new download, not for old bytes.
    LengthOnly,
    /// A shared strong validator is equal.
    Validated,
}

pub fn mirror_identity(
    primary_len: Option<u64>,
    primary_etag: &str,
    candidate_len: Option<u64>,
    candidate_etag: &str,
) -> MirrorIdentity {
    let lengths_match = match (primary_len, candidate_len) {
        (Some(left), Some(right)) if left != right => return MirrorIdentity::Mismatch,
        (Some(_), Some(_)) => true,
        _ => false,
    };
    // Last-Modified is origin-local, so only strong ETags are compared across hosts.
    let primary = Validators {
        etag: primary_etag,
        last_modified: "",
    };
    let candidate = Validators {
        etag: candidate_etag,
        last_modified: "",
    };
    match compare_validators(primary, candidate) {
        ValidatorMatch::Conflict => MirrorIdentity::Mismatch,
        ValidatorMatch::Confirmed => MirrorIdentity::Validated,
        // If either length is unknown, nothing identifies the mirror's entity.
        ValidatorMatch::Unverified if lengths_match => MirrorIdentity::LengthOnly,
        ValidatorMatch::Unverified => MirrorIdentity::Mismatch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_keys_preserve_case_sensitive_userinfo_and_empty_path_segments() {
        let primary = "https://User@host//a";
        let mirrors = [
            "https://user@HOST//a".to_owned(),
            "https://User@host/a".to_owned(),
        ];
        assert_eq!(normalize_mirror_urls(primary, &mirrors), mirrors);
    }

    #[test]
    fn empty_mirrors_are_noop() {
        assert!(normalize_mirror_urls("https://cdn.example/a.bin", &[]).is_empty());
    }

    #[test]
    fn mirrors_drop_primary_and_duplicates() {
        let mirrors = normalize_mirror_urls(
            "https://CDN.example/a.bin",
            &[
                "https://cdn.example/a.bin".into(),
                "https://mirror.example/a.bin".into(),
                "https://mirror.example/a.bin".into(),
            ],
        );
        assert_eq!(mirrors, vec!["https://mirror.example/a.bin"]);
    }

    #[test]
    fn root_query_preserves_signed_value_case() {
        assert_eq!(
            canonical_http_url("https://CDN.example?token=ABC#fragment"),
            "https://cdn.example/?token=ABC"
        );
        let mirrors = normalize_mirror_urls(
            "https://cdn.example?token=ABC",
            &[
                "https://CDN.example/?token=ABC#fragment".into(),
                "https://cdn.example?token=abc".into(),
            ],
        );
        assert_eq!(mirrors, vec!["https://cdn.example?token=abc"]);
    }

    #[test]
    fn mirrors_drop_crlf_urls() {
        let mirrors = normalize_mirror_urls(
            "https://cdn.example/a.bin",
            &["https://mirror.example/a.bin\r\nX: 1".into()],
        );
        assert!(mirrors.is_empty());
    }

    #[test]
    fn weak_etag_does_not_block_length_match() {
        assert_eq!(
            mirror_identity(Some(10), "W/\"1\"", Some(10), "W/\"2\""),
            MirrorIdentity::LengthOnly
        );
        assert_eq!(
            mirror_identity(Some(10), "\"abc\"", Some(10), "\"xyz\""),
            MirrorIdentity::Mismatch
        );
        assert_eq!(
            mirror_identity(Some(10), "\"abc\"", Some(10), ""),
            MirrorIdentity::LengthOnly
        );
        assert_eq!(
            mirror_identity(Some(10), "\"abc\"", Some(10), "\"abc\""),
            MirrorIdentity::Validated
        );
    }

    #[test]
    fn unknown_length_requires_matching_strong_etag() {
        assert_eq!(
            mirror_identity(Some(10), "", None, ""),
            MirrorIdentity::Mismatch
        );
        assert_eq!(
            mirror_identity(None, "", None, ""),
            MirrorIdentity::Mismatch
        );
        assert_eq!(
            mirror_identity(None, "\"same\"", None, "\"same\""),
            MirrorIdentity::Validated
        );
        assert_eq!(
            mirror_identity(None, "W/\"same\"", None, "W/\"same\""),
            MirrorIdentity::Mismatch
        );
    }
}
