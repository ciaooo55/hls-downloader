//! Clipboard.

use super::*;

pub(super) fn percent_decode_utf8(input: &str) -> String {
    percent_encoding::percent_decode_str(input)
        .decode_utf8()
        .map_or_else(|_| input.to_owned(), |decoded| decoded.into_owned())
}

/// Validates whether `raw` clipboard text is a single-line `<= 4096`-char
/// supported download URL (`http://`, `https://`, `ftp://`, `sftp://`)
/// and returns `(normalized_url, inferred_filename)`.
pub(crate) fn passive_clipboard_url_prefill(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.contains(['\r', '\n'])
        || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }

    let (scheme, rest) = trimmed.split_once("://")?;
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "ftp" | "sftp"
    ) {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("").trim();
    if host.is_empty()
        || (!host.contains('.')
            && !host.eq_ignore_ascii_case("localhost")
            && !host.starts_with('['))
    {
        return None;
    }
    let without_tail = rest.split(['?', '#']).next().unwrap_or(rest);
    let path = without_tail
        .split_once('/')
        .map(|(_, path)| path)
        .unwrap_or("");
    let leaf = path.rsplit('/').find(|seg| !seg.is_empty()).unwrap_or("");
    let inferred = if let Some((stem, ext)) = leaf.rsplit_once('.') {
        if !stem.is_empty() && !ext.is_empty() && ext.len() <= 12 {
            let decoded = percent_decode_utf8(leaf);
            let clean = crate::target_check::fix_name(&decoded);
            if clean == "download" {
                String::new()
            } else {
                clean
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    Some((trimmed.to_owned(), inferred))
}

pub(crate) fn apply_passive_clipboard_prefill(editor: &TaskEditorWindow, raw: &str) -> bool {
    if editor.get_mode().as_str() != "new" || !editor.get_url().trim().is_empty() {
        return false;
    }
    let Some((url, filename)) = passive_clipboard_url_prefill(raw) else {
        return false;
    };
    let lower_name = filename.to_ascii_lowercase();
    let kind = kind_label(if lower_name.ends_with(".m3u8") {
        ResourceKind::Hls
    } else if lower_name.ends_with(".mpd") {
        ResourceKind::Dash
    } else {
        ResourceKind::File
    });
    editor.set_url(url.into());
    if !filename.is_empty() && editor.get_filename().trim().is_empty() {
        editor.set_filename(filename.into());
        editor.set_suggested_filename(true);
    }
    editor.set_kind(kind.into());
    editor.set_result_tone("info".into());
    editor.set_result("已自动填入剪贴板链接".into());
    true
}
