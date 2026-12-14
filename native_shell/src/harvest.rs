//! Single-page link harvest. No JS, no crawl, no HEAD probes.

#[derive(Debug, Clone, PartialEq)]
pub struct HarvestLink {
    pub url: String,
    pub filename: String,
    pub extension: String,
    pub category: String,
    pub size_hint: u64,
}

const DEFAULT_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "ts", "flv", "mp3", "m4a", "aac", "flac", "wav",
    "ogg", "opus", "zip", "7z", "rar", "tar", "gz", "bz2", "xz", "iso", "exe", "msi", "msix",
    "appx", "dmg", "apk", "deb", "rpm", "pdf", "epub", "doc", "docx", "xls", "xlsx", "ppt", "pptx",
    "m3u8", "mpd", "m3u", "bin", "meta4", "metalink",
];

pub fn harvest_html(html: &str, base: &str) -> Vec<HarvestLink> {
    harvest_html_filtered(html, base, 0)
}

pub fn harvest_html_filtered(html: &str, base: &str, min_bytes: u64) -> Vec<HarvestLink> {
    let mut links = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (raw, tag_size) in extract_urls(html, base) {
        if !seen.insert(raw.clone()) {
            continue;
        }
        if let Some(mut link) = to_link(&raw) {
            if link.size_hint == 0 {
                link.size_hint = tag_size;
            }
            if min_bytes > 0 && link.size_hint > 0 && link.size_hint < min_bytes {
                continue;
            }
            links.push(link);
            if links.len() >= 100 {
                break;
            }
        }
    }
    links
}

const MAX_HARVEST_URLS: usize = 512;
const MAX_CANDIDATE_SCANS: usize = 4096;

fn extract_urls(html: &str, base: &str) -> Vec<(String, u64)> {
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
        let mut bound = 200.min(after.len());
        while bound > 0 && !after.is_char_boundary(bound) {
            bound -= 1;
        }
        let window = &after[..bound];
        let lookahead = window.split('>').next().unwrap_or(window);
        let tag_size = parse_data_size(lookahead);
        // 不可下载的地址（图片、脚本等）不占用链接配额，否则会挤掉后面的下载链接。
        if let Some(url) = resolve(base, value).filter(|url| to_link(url).is_some()) {
            urls.push((url, tag_size));
        }
        if urls.len() >= MAX_HARVEST_URLS || href_scans >= MAX_CANDIDATE_SCANS {
            break;
        }
    }
    if urls.len() < MAX_HARVEST_URLS {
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
                    urls.push((url, 0));
                }
            }
            search = &slice[end.max(1)..];
            if urls.len() >= MAX_HARVEST_URLS || abs_scans >= MAX_CANDIDATE_SCANS {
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

fn parse_data_size(tag: &str) -> u64 {
    let lower = tag.to_ascii_lowercase();
    for key in ["data-size=\"", "data-size='", "datasize=\"", "size=\""] {
        if let Some(index) = lower.find(key) {
            let rest = &tag[index + key.len()..];
            let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if let Ok(value) = digits.parse::<u64>() {
                return value;
            }
        }
    }
    0
}

fn size_hint_from_url(url: &str) -> u64 {
    let query = url.split_once('?').map(|(_, rest)| rest).unwrap_or("");
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or(("", ""));
        if matches!(key, "size" | "filesize" | "clen") {
            if let Ok(parsed) = value.parse::<u64>() {
                return parsed;
            }
        }
    }
    0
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

pub(crate) fn resolve(base: &str, reference: &str) -> Option<String> {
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

fn to_link(url: &str) -> Option<HarvestLink> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let filename = path
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("download");
    let extension = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if !DEFAULT_EXTS.iter().any(|item| *item == extension) {
        return None;
    }
    Some(HarvestLink {
        url: url.to_string(),
        filename: filename.to_string(),
        extension: extension.clone(),
        category: category_for(&extension).into(),
        size_hint: size_hint_from_url(url),
    })
}

pub fn category_for(extension: &str) -> &'static str {
    match extension {
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "ts" | "flv" => "video",
        "mp3" | "m4a" | "aac" | "flac" | "wav" | "ogg" | "opus" => "audio",
        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "iso" => "archive",
        "pdf" | "epub" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" => "document",
        "exe" | "msi" | "msix" | "appx" | "dmg" | "apk" | "deb" | "rpm" => "program",
        "m3u8" | "mpd" | "m3u" => "playlist",
        _ => "other",
    }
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
    fn next_tag_size_does_not_apply_to_preceding_link() {
        let html = r#"<a href="a.zip"></a><a href="b.zip" data-size="420">"#;
        let links = extract_urls(html, "https://site.test/index.html");
        assert_eq!(
            links,
            [
                ("https://site.test/a.zip".into(), 0),
                ("https://site.test/b.zip".into(), 420)
            ]
        );
    }

    #[test]
    fn adversarial_unicode_links_never_split_utf8() {
        let links = harvest_html("<a href=中文.zip>下载</a>", "https://site.test/page");
        assert!(links
            .iter()
            .any(|link| link.url == "https://site.test/中文.zip"));
        let long = format!("https://cdn.test/{}.zip", "中".repeat(700));
        let _ = harvest_html(&long, "https://site.test/page");
    }

    #[test]
    fn image_sources_do_not_use_up_the_link_quota() {
        let html = format!(
            "{}<a href=\"late.zip\">zip</a>",
            "<img src=\"p.png\">".repeat(MAX_HARVEST_URLS + 8)
        );
        let urls: Vec<_> = harvest_html(&html, "https://site.test/")
            .into_iter()
            .map(|item| item.url)
            .collect();
        assert_eq!(urls, ["https://site.test/late.zip"]);
    }

    #[test]
    fn harvests_media_src_attributes() {
        let html = r#"<video src="clip.mp4"></video><source SRC='/v/a.m3u8'><img src="logo.png">"#;
        let urls: Vec<_> = harvest_html(html, "https://site.test/watch/")
            .into_iter()
            .map(|item| item.url)
            .collect();
        assert_eq!(
            urls,
            [
                "https://site.test/watch/clip.mp4",
                "https://site.test/v/a.m3u8"
            ]
        );
    }

    #[test]
    fn harvests_href_and_absolute_file_links() {
        let html = r#"<html><a href="/files/a.mp4">a</a><a href="https://cdn.test/b.zip">b</a><a href="/about">no</a></html>"#;
        let links = harvest_html(html, "https://site.test/page");
        assert!(links.iter().any(|item| item.url.ends_with("/files/a.mp4")));
        assert!(links.iter().any(|item| item.url.ends_with("/b.zip")));
        assert!(links.iter().any(|item| item.category == "video"));
        assert!(links.iter().any(|item| item.category == "archive"));
        assert!(links
            .iter()
            .all(|item| item.url != "https://site.test/about"));
        let sized = harvest_html_filtered(
            r#"<a href="/files/tiny.mp4" data-size="100">t</a><a href="/files/big.mp4" data-size="9000">b</a>"#,
            "https://site.test/page",
            1000,
        );
        assert!(sized
            .iter()
            .any(|item| item.url.ends_with("/files/big.mp4")));
        assert!(sized
            .iter()
            .all(|item| !item.url.ends_with("/files/tiny.mp4")));
        let html = r#"<a href="javascript:alert(1)">x</a><a href="JAVASCRIPT:alert(1)">y</a><a href="file:///C:/secret.mp4">z</a><a href="&#xFEFF;javascript:alert(1)">b</a><a href="ms-msdt:foo.mp4">m</a>"#;
        let links = harvest_html(html, "https://site.test/page");
        assert!(links.is_empty());
    }

    #[test]
    fn harvests_case_insensitive_and_relative_hrefs() {
        let html = r#"<a HREF="child.zip">child</a><a HrEf="../parent.mp4?download=1">parent</a>"#;
        let links = harvest_html(html, "https://site.test/dir/page.html?token=secret");
        assert!(links
            .iter()
            .any(|item| item.url == "https://site.test/dir/child.zip"));
        assert!(links
            .iter()
            .any(|item| item.url == "https://site.test/parent.mp4?download=1"));
        assert!(harvest_html(r#"<a HREF="child.zip">x</a>"#, "file:///C:/page.html").is_empty());
    }

    #[test]
    fn harvests_query_only_href_against_current_document() {
        let links = harvest_html(
            r#"<a href="?download=1">download</a>"#,
            "https://site.test/dir/file.zip?token=secret",
        );
        assert!(links
            .iter()
            .any(|item| item.url == "https://site.test/dir/file.zip?download=1"));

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
    fn case_distinct_paths_survive_harvest_dedup() {
        let html =
            r#"<a href="https://cdn.test/A.zip">A</a><a href="https://cdn.test/a.zip">a</a>"#;
        let links = harvest_html(html, "https://site.test/page");
        assert!(links
            .iter()
            .any(|item| item.url == "https://cdn.test/A.zip"));
        assert!(links
            .iter()
            .any(|item| item.url == "https://cdn.test/a.zip"));
    }

    #[test]
    fn adversarial_8mib_malformed_candidates_finish_quickly_with_bounded_scans() {
        use std::time::{Duration, Instant};

        let adversarial_abs = "http://&#1; ".repeat(700_000);
        assert!(adversarial_abs.len() > 8 * 1024 * 1024);
        let started = Instant::now();
        let abs_links = harvest_html(&adversarial_abs, "https://site.test/page");
        assert!(abs_links.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "8 MiB malformed absolute candidates took {:?}",
            started.elapsed()
        );

        let adversarial_href = "href=\"&#1;\" ".repeat(700_000);
        assert!(adversarial_href.len() > 8 * 1024 * 1024);
        let started = Instant::now();
        let href_links = harvest_html(&adversarial_href, "https://site.test/page");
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
        let extracted = harvest_html(&large_valid, "https://site.test/page");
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
        assert!(harvest_html(&capped, "https://site.test/page").is_empty());
    }
}
