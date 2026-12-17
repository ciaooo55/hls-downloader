//! Download links in local HTML imports and shared URL path normalization.

const DEFAULT_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "ts", "flv", "mp3", "m4a", "aac", "flac", "wav",
    "ogg", "opus", "zip", "7z", "rar", "tar", "gz", "bz2", "xz", "iso", "exe", "msi", "msix",
    "appx", "dmg", "apk", "deb", "rpm", "pdf", "epub", "doc", "docx", "xls", "xlsx", "ppt", "pptx",
    "m3u8", "mpd", "m3u", "bin", "meta4", "metalink",
];

pub(crate) fn file_links(html: &str, base: &str) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    extract_urls(html, base)
        .into_iter()
        .filter(|url| is_download_url(url) && seen.insert(url.clone()))
        .take(100)
        .collect()
}

const MAX_HTML_URLS: usize = 512;
const MAX_CANDIDATE_SCANS: usize = 4096;

fn extract_urls(html: &str, base: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = html;
    let mut href_scans = 0usize;
    while let Some(start) = find_link_attribute(rest) {
        href_scans += 1;
        let after = rest[start..].trim_start();
        let (value, remaining) = match after.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let tail = &after[1..];
                tail.split_once(quote).unwrap_or((tail, ""))
            }
            Some(_) => {
                let end = after
                    .find(|ch: char| ch.is_whitespace() || ch == '>')
                    .unwrap_or(after.len());
                (&after[..end], &after[end..])
            }
            None => break,
        };
        rest = remaining;
        // 不可下载的地址（图片、脚本等）不占用链接配额，否则会挤掉后面的下载链接。
        if let Some(url) = resolve(base, value).filter(|url| is_download_url(url)) {
            urls.push(url);
        }
        if urls.len() >= MAX_HTML_URLS || href_scans >= MAX_CANDIDATE_SCANS {
            break;
        }
    }
    if urls.len() < MAX_HTML_URLS {
        let mut search = html;
        let mut abs_scans = 0usize;
        while let Some(index) = find_abs(search) {
            abs_scans += 1;
            let slice = &search[index..];
            let end = slice
                .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '<' | '"' | '\'' | ')'))
                .unwrap_or(slice.len());
            if end <= 2048 {
                let raw = slice[..end].trim_end_matches(['.', ',', ';']);
                if let Some(url) = resolve(base, raw) {
                    urls.push(url);
                }
            }
            search = &slice[end.max(1)..];
            if urls.len() >= MAX_HTML_URLS || abs_scans >= MAX_CANDIDATE_SCANS {
                break;
            }
        }
    }
    urls
}

/// 返回下一个 `href=` 或 `src=`（`<video>`、`<source>`、`<audio>` 的地址）取值的起始位置。
fn find_link_attribute(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len()).find_map(|index| {
        let rest = &bytes[index..];
        [b"href=".as_slice(), b"src="]
            .into_iter()
            .find(|name| rest.len() >= name.len() && rest[..name.len()].eq_ignore_ascii_case(name))
            .map(|name| index + name.len())
    })
}

fn find_abs(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while let Some(rel) = bytes[cursor..].iter().position(|&b| b == b':') {
        let pos = cursor + rel;
        if bytes.get(pos..pos + 3) == Some(b"://") {
            if pos >= 5 && bytes[pos - 5..pos].eq_ignore_ascii_case(b"https") {
                return Some(pos - 5);
            }
            if pos >= 4 {
                let four = &bytes[pos - 4..pos];
                if four.eq_ignore_ascii_case(b"http")
                    || four.eq_ignore_ascii_case(b"ftps")
                    || four.eq_ignore_ascii_case(b"sftp")
                {
                    return Some(pos - 4);
                }
            }
            if pos >= 3 && bytes[pos - 3..pos].eq_ignore_ascii_case(b"ftp") {
                return Some(pos - 3);
            }
        }
        cursor = pos + 1;
    }
    None
}

fn resolve(base: &str, reference: &str) -> Option<String> {
    let decoded = html_unescape(reference.trim());
    let value = decoded.trim_start_matches('\u{feff}');
    if value.is_empty() || value.starts_with('#') || value.chars().any(|ch| ch.is_control()) {
        return None;
    }
    if crate::http_engine::remote_resource_url_allowed(value) {
        return Some(value.to_string());
    }
    if crate::http_engine::has_absolute_scheme(value) {
        return None;
    }
    let clean_base = base.split(['?', '#']).next().unwrap_or(base);
    let scheme_end = clean_base.find("://")?;
    let scheme = clean_base[..scheme_end].to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ftp" | "ftps" | "sftp") {
        return None;
    }
    if value.starts_with("//") {
        return Some(format!("{scheme}:{value}"));
    }
    let authority_start = scheme_end + 3;
    let path_start = clean_base[authority_start..]
        .find('/')
        .map(|index| authority_start + index);
    let origin_end = path_start.unwrap_or(clean_base.len());
    let origin = &clean_base[..origin_end];
    let (reference_path, suffix) = split_reference_suffix(value);
    if reference_path.is_empty() {
        let current_path = path_start.map(|index| &clean_base[index..]).unwrap_or("/");
        return Some(format!("{origin}{current_path}{suffix}"));
    }
    let joined_path = if reference_path.starts_with('/') {
        reference_path.to_string()
    } else {
        let base_path = path_start.map(|index| &clean_base[index..]).unwrap_or("/");
        let directory = base_path
            .rsplit_once('/')
            .map(|(directory, _)| directory)
            .unwrap_or("");
        format!("{directory}/{reference_path}")
    };
    let path = normalize_url_path(&joined_path);
    Some(format!("{origin}{path}{suffix}"))
}

fn split_reference_suffix(value: &str) -> (&str, &str) {
    value
        .find(['?', '#'])
        .map(|index| (&value[..index], &value[index..]))
        .unwrap_or((value, ""))
}

pub(crate) fn normalize_url_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let preserve_trailing_slash =
        path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." => {
                let at_absolute_root = absolute && parts.len() == 1 && parts[0].is_empty();
                if !at_absolute_root {
                    parts.pop();
                }
            }
            _ => parts.push(part),
        }
    }
    let mut normalized = parts.join("/");
    if absolute && !normalized.starts_with('/') {
        normalized.insert(0, '/');
    }
    if absolute && normalized.is_empty() {
        normalized.push('/');
    }
    if preserve_trailing_slash && !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

fn is_download_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let Some(filename) = path.rsplit('/').find(|part| !part.is_empty()) else {
        return false;
    };
    filename.rsplit_once('.').is_some_and(|(_, extension)| {
        DEFAULT_EXTS
            .iter()
            .any(|item| item.eq_ignore_ascii_case(extension))
    })
}

fn html_unescape(value: &str) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some(relative) = value[cursor..].find('&') {
        let start = cursor + relative;
        decoded.push_str(&value[cursor..start]);
        let rest = &value[start..];
        if let Some((character, consumed)) = decode_html_entity(rest) {
            decoded.push(character);
            cursor = start + consumed;
        } else {
            decoded.push('&');
            cursor = start + 1;
        }
    }
    decoded.push_str(&value[cursor..]);
    decoded
}

fn decode_html_entity(value: &str) -> Option<(char, usize)> {
    for (entity, character) in [
        ("&amp;", '&'),
        ("&quot;", '"'),
        ("&apos;", '\''),
        ("&lt;", '<'),
        ("&gt;", '>'),
    ] {
        if value.starts_with(entity) {
            return Some((character, entity.len()));
        }
    }
    let numeric = value.strip_prefix("&#")?;
    let end = numeric.find(';')?;
    if end == 0 || end > 8 {
        return None;
    }
    let token = &numeric[..end];
    let (digits, radix) = token
        .strip_prefix('x')
        .or_else(|| token.strip_prefix('X'))
        .map(|digits| (digits, 16))
        .unwrap_or((token, 10));
    if digits.is_empty() {
        return None;
    }
    let scalar = u32::from_str_radix(digits, radix).ok()?;
    let character = char::from_u32(scalar)?;
    Some((character, 2 + end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adversarial_unicode_links_never_split_utf8() {
        let links = file_links("<a href=中文.zip>下载</a>", "https://site.test/page");
        assert!(links
            .iter()
            .any(|link| link == "https://site.test/中文.zip"));
        let long = format!("https://cdn.test/{}.zip", "中".repeat(700));
        let _ = file_links(&long, "https://site.test/page");
    }

    #[test]
    fn image_sources_do_not_use_up_the_link_quota() {
        let html = format!(
            "{}<a href=\"late.zip\">zip</a>",
            "<img src=\"p.png\">".repeat(MAX_HTML_URLS + 8)
        );
        let urls = file_links(&html, "https://site.test/");
        assert_eq!(urls, ["https://site.test/late.zip"]);
    }

    #[test]
    fn extracts_media_src_attributes() {
        let html = r#"<video src="clip.mp4"></video><source SRC='/v/a.m3u8'><img src="logo.png">"#;
        let urls = file_links(html, "https://site.test/watch/");
        assert_eq!(
            urls,
            [
                "https://site.test/watch/clip.mp4",
                "https://site.test/v/a.m3u8"
            ]
        );
    }

    #[test]
    fn extracts_href_and_absolute_file_links() {
        let html = r#"<html><a href="/files/a.mp4">a</a><a href="https://cdn.test/b.zip">b</a><a href="/about">no</a></html>"#;
        let links = file_links(html, "https://site.test/page");
        assert!(links.iter().any(|item| item.ends_with("/files/a.mp4")));
        assert!(links.iter().any(|item| item.ends_with("/b.zip")));
        assert!(links.iter().all(|item| item != "https://site.test/about"));
        let html = r#"<a href="javascript:alert(1)">x</a><a href="JAVASCRIPT:alert(1)">y</a><a href="file:///C:/secret.mp4">z</a><a href="&#xFEFF;javascript:alert(1)">b</a><a href="ms-msdt:foo.mp4">m</a>"#;
        let links = file_links(html, "https://site.test/page");
        assert!(links.is_empty());
    }

    #[test]
    fn extracts_case_insensitive_and_relative_hrefs() {
        let html = r#"<a HREF="child.zip">child</a><a HrEf="../parent.mp4?download=1">parent</a>"#;
        let links = file_links(html, "https://site.test/dir/page.html?token=secret");
        assert!(links
            .iter()
            .any(|item| item == "https://site.test/dir/child.zip"));
        assert!(links
            .iter()
            .any(|item| item == "https://site.test/parent.mp4?download=1"));
        assert!(file_links(r#"<a HREF="child.zip">x</a>"#, "file:///C:/page.html").is_empty());
    }

    #[test]
    fn extracts_query_only_href_against_current_document() {
        let links = file_links(
            r#"<a href="?download=1">download</a>"#,
            "https://site.test/dir/file.zip?token=secret",
        );
        assert!(links
            .iter()
            .any(|item| item == "https://site.test/dir/file.zip?download=1"));

        assert_eq!(
            resolve("https://site.test/dir/?token=secret", "?download=1"),
            Some("https://site.test/dir/?download=1".to_string())
        );
    }

    #[test]
    fn preserves_repeated_path_separators_when_resolving_links() {
        assert_eq!(
            resolve("https://site.test/dir/page.html", "/cdn//signed/file.zip"),
            Some("https://site.test/cdn//signed/file.zip".to_string())
        );
        assert_eq!(
            resolve(
                "https://site.test/dir/sub/page.html",
                "../assets//signed/./file.zip"
            ),
            Some("https://site.test/dir/assets//signed/file.zip".to_string())
        );
        assert_eq!(normalize_url_path("/a//b/../c/"), "/a//c/");
        assert_eq!(normalize_url_path("/a/b/.."), "/a/");
    }

    #[test]
    fn decodes_numeric_html_entities_without_double_decoding() {
        for entity in ["&#38;", "&#x26;", "&#X26;"] {
            assert_eq!(
                resolve(
                    "https://site.test/page",
                    &format!("https://cdn.test/file.zip?x=1{entity}y=2")
                ),
                Some("https://cdn.test/file.zip?x=1&y=2".to_string())
            );
        }
        assert_eq!(html_unescape("&amp;#38;"), "&#38;");
        assert!(resolve("https://site.test/page", "&#xFEFF;javascript:alert(1).mp4").is_none());
    }

    #[test]
    fn case_distinct_paths_survive_link_dedup() {
        let html =
            r#"<a href="https://cdn.test/A.zip">A</a><a href="https://cdn.test/a.zip">a</a>"#;
        let links = file_links(html, "https://site.test/page");
        assert!(links.iter().any(|item| item == "https://cdn.test/A.zip"));
        assert!(links.iter().any(|item| item == "https://cdn.test/a.zip"));
    }

    #[test]
    fn adversarial_8mib_malformed_candidates_finish_quickly_with_bounded_scans() {
        use std::time::{Duration, Instant};

        let adversarial_abs = "http://&#1; ".repeat(700_000);
        assert!(adversarial_abs.len() > 8 * 1024 * 1024);
        let started = Instant::now();
        let abs_links = file_links(&adversarial_abs, "https://site.test/page");
        assert!(abs_links.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "8 MiB malformed absolute candidates took {:?}",
            started.elapsed()
        );

        let adversarial_href = "href=\"&#1;\" ".repeat(700_000);
        assert!(adversarial_href.len() > 8 * 1024 * 1024);
        let started = Instant::now();
        let href_links = file_links(&adversarial_href, "https://site.test/page");
        assert!(href_links.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "8 MiB malformed href candidates took {:?}",
            started.elapsed()
        );

        let mut large_valid = "plain text without schemes ".repeat(320_000);
        large_valid.push_str(
            " HTTPS://cdn.test/video.mp4 FTPS://cdn.test/archive.7z SFTP://cdn.test/manual.pdf FTP://cdn.test/image.iso MAGNET:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567 ",
        );
        assert!(large_valid.len() > 8 * 1024 * 1024);
        let started = Instant::now();
        let extracted = file_links(&large_valid, "https://site.test/page");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "8 MiB valid tail scan took {:?}",
            started.elapsed()
        );
        assert_eq!(extracted.len(), 4);

        let capped = format!(
            "{}https://cdn.test/unreachable.mp4",
            "http://&#1; ".repeat(MAX_CANDIDATE_SCANS + 200)
        );
        assert!(file_links(&capped, "https://site.test/page").is_empty());
    }
}
