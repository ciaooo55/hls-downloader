//! Local .url / .magnet / playlist / HTML import for the v7 Rust Core.

use crate::ResourceKind;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const MAX_LINK_FILE_BYTES: u64 = 256 * 1024;
const MEDIA_PROBE_BYTES: u64 = 4 * 1024;
const MAX_TORRENT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LINK_URLS: usize = 100;
pub(crate) const MAX_TEXT_URLS: usize = 1_000;
const UNSUPPORTED_MEDIA_IMPORT: &str =
    "无法将此本地媒体文件导入为下载任务，请拖入链接文件、种子（.torrent）或下载清单";

#[derive(Debug)]
pub(crate) struct ImportedLinks {
    pub urls: Vec<String>,
    pub kind: Option<ResourceKind>,
}

/// If `source` is a local file (or `file://` URL), expand it into download links.
/// Remote http(s)/ftp/sftp/magnet strings return `Ok(None)` so the caller keeps them as-is.
pub(crate) fn expand_source(source: &str) -> Result<Option<ImportedLinks>, String> {
    let Some(path) = local_source_path(source) else {
        return Ok(None);
    };
    Ok(Some(links_from_path(&path)?))
}

pub(crate) fn local_source_path(source: &str) -> Option<PathBuf> {
    let trimmed = source.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("magnet:")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("sftp://")
    {
        return None;
    }
    let path = decode_local_path(trimmed);
    if !path.is_file() {
        return None;
    }
    Some(path)
}

fn links_from_path(path: &Path) -> Result<ImportedLinks, String> {
    let meta = fs::metadata(path).map_err(|error| error.to_string())?;
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "torrent" {
        if meta.len() == 0 || meta.len() > MAX_TORRENT_FILE_BYTES {
            return Err("torrent file is empty or too large".into());
        }
        return Ok(ImportedLinks {
            urls: vec![path.to_string_lossy().into_owned()],
            kind: None,
        });
    }
    if meta.len() == 0 {
        return Err("link file is empty or too large".into());
    }
    let oversized = meta.len() > MAX_LINK_FILE_BYTES;
    let read_limit = if oversized {
        MEDIA_PROBE_BYTES
    } else {
        MAX_LINK_FILE_BYTES + 1
    };
    let mut data = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(read_limit).read_to_end(&mut data))
        .map_err(|error| error.to_string())?;
    if has_media_container_header(&data) {
        return Err(UNSUPPORTED_MEDIA_IMPORT.into());
    }
    if oversized || data.is_empty() || data.len() as u64 > MAX_LINK_FILE_BYTES {
        if has_media_extension(&ext) && has_binary_link_bytes(&data) {
            return Err(UNSUPPORTED_MEDIA_IMPORT.into());
        }
        return Err("link file is empty or too large".into());
    }
    let text = decode_link_bytes(&data);
    if ext == "mpd" {
        return extract_mpd_links(&text);
    }
    let urls = if ext == "meta4" || ext == "metalink" {
        vec![text]
    } else {
        match extract_download_urls(&text, &ext) {
            Err(_) if has_media_extension(&ext) && has_binary_link_bytes(&data) => {
                return Err(UNSUPPORTED_MEDIA_IMPORT.into());
            }
            result => result?,
        }
    };
    Ok(ImportedLinks { urls, kind: None })
}

fn has_media_container_header(data: &[u8]) -> bool {
    data.starts_with(b"\x1a\x45\xdf\xa3")
        || (data.get(4..8) == Some(b"ftyp") && data[..4].contains(&0))
}

fn has_media_extension(ext: &str) -> bool {
    matches!(
        ext,
        "mp4"
            | "m4v"
            | "3gp"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "wmv"
            | "mpg"
            | "mpeg"
            | "flv"
            | "ts"
            | "m2ts"
            | "mts"
            | "mp3"
            | "m4a"
            | "mka"
            | "aac"
            | "ac3"
            | "eac3"
            | "flac"
            | "ogg"
            | "opus"
            | "wav"
            | "wma"
    )
}

fn has_binary_link_bytes(data: &[u8]) -> bool {
    if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
        return decode_link_bytes(data)
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n' | '\r'));
    }
    data.iter()
        .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\t' | b'\n' | b'\r'))
        || std::str::from_utf8(data).is_err_and(|error| error.error_len().is_some())
}

fn decode_local_path(source: &str) -> PathBuf {
    let trimmed = source.trim().trim_matches('"');
    let rest = if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        &trimmed[5..]
    } else {
        return PathBuf::from(trimmed);
    };
    let rest = rest.trim_start_matches('/');
    let decoded = percent_decode(rest);
    let decoded = decoded
        .strip_prefix("localhost/")
        .or_else(|| decoded.strip_prefix("localhost\\"))
        .unwrap_or(&decoded);
    let decoded = if cfg!(windows) {
        decoded.replace('/', "\\")
    } else {
        decoded.replace('\\', "/")
    };
    if cfg!(windows) || decoded.starts_with('/') {
        PathBuf::from(decoded)
    } else {
        PathBuf::from(format!("/{decoded}"))
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex(bytes[index + 1]), from_hex(bytes[index + 2])) {
                out.push((hi << 4) | lo);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_link_bytes(data: &[u8]) -> String {
    if data.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = data[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if data.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = data[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if data.starts_with(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(&data[3..]).into_owned();
    }
    String::from_utf8_lossy(data).into_owned()
}

pub fn extract_download_urls(text: &str, suffix: &str) -> Result<Vec<String>, String> {
    let ext = suffix.trim().trim_start_matches('.').to_ascii_lowercase();
    let body = text;
    if ext == "url" || body.to_ascii_lowercase().contains("[internetshortcut]") {
        return Ok(vec![url_from_internet_shortcut(body)?]);
    }
    if ext == "magnet" {
        return Ok(vec![url_from_plain_text(body)?]);
    }
    if ext == "m3u" || ext == "m3u8" {
        return extract_playlist_urls(body);
    }
    if ext == "html" || ext == "htm" {
        return extract_html_urls(body);
    }
    if ext == "txt" || ext == "urls" {
        return extract_text_urls(body);
    }
    Ok(vec![extract_download_url(body)?])
}

fn extract_download_url(text: &str) -> Result<String, String> {
    let lowered = text
        .trim_start_matches(['\u{feff}', ' '])
        .to_ascii_lowercase();
    if lowered.starts_with("[internetshortcut]") || lowered.contains("\nurl=") {
        return url_from_internet_shortcut(text);
    }
    url_from_plain_text(text)
}

fn url_from_internet_shortcut(text: &str) -> Result<String, String> {
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.to_ascii_lowercase().starts_with("url=") {
            return normalize_download_url(&stripped[4..]);
        }
    }
    Err("shortcut has no URL=".into())
}

fn url_from_plain_text(text: &str) -> Result<String, String> {
    for line in text.lines() {
        let candidate = line.trim();
        if candidate.is_empty() || candidate.starts_with('#') || candidate.starts_with(';') {
            continue;
        }
        return normalize_download_url(candidate);
    }
    Err("text file has no download link".into())
}

fn extract_text_urls(text: &str) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for line in text.lines() {
        let candidate = line.trim();
        if candidate.is_empty() || candidate.starts_with('#') || candidate.starts_with(';') {
            continue;
        }
        if let Ok(url) = normalize_download_url(candidate) {
            if seen.insert(url.clone()) {
                found.push(url);
                if found.len() > MAX_TEXT_URLS {
                    return Err(format!(
                        "URL 列表一次最多导入 {MAX_TEXT_URLS} 项，请拆分文件后导入"
                    ));
                }
            }
        }
    }
    if found.is_empty() {
        Err("text file has no download link".into())
    } else {
        Ok(found)
    }
}

fn extract_playlist_urls(text: &str) -> Result<Vec<String>, String> {
    let urls = collect_absolute_urls(text);
    if urls.is_empty() {
        return Err("playlist has no remote download link".into());
    }
    let upper = text.to_ascii_uppercase();
    let playlists: Vec<_> = urls
        .iter()
        .filter(|url| {
            path_suffix(url) == ".m3u8" || path_suffix(url) == ".m3u" || path_suffix(url) == ".mpd"
        })
        .cloned()
        .collect();
    if upper.contains("#EXT-X-STREAM-INF") {
        return Ok(if playlists.is_empty() {
            urls
        } else {
            playlists
        });
    }
    if upper.contains("#EXTINF") {
        if !playlists.is_empty() {
            return Ok(playlists);
        }
        let segment_count = urls.iter().filter(|url| is_segment_url(url)).count();
        if segment_count >= 3 || segment_count == urls.len() {
            return Err("这是本地分片播放列表，请改用网页或远程 m3u8 地址".into());
        }
    }
    let files: Vec<_> = urls
        .iter()
        .filter(|url| !is_segment_url(url))
        .cloned()
        .collect();
    Ok(if files.is_empty() { urls } else { files })
}

fn extract_mpd_links(text: &str) -> Result<ImportedLinks, String> {
    let document = crate::media::parse_mpd_document(text)
        .map_err(|error| format!("DASH 清单解析失败: {error}"))?;
    let root = document.root_element();
    let mut seen = BTreeSet::new();
    let locations: Vec<_> = root
        .children()
        .filter(|node| {
            node.has_tag_name("Location")
                && node.tag_name().namespace() == root.tag_name().namespace()
        })
        .filter_map(|node| normalize_download_url(node.text()?).ok())
        .filter(|url| crate::http_engine::http_fetch_url_allowed(url))
        .filter(|url| crate::net_policy::parse_url_authority(url).is_some())
        .filter(|url| seen.insert(url.clone()))
        .take(MAX_LINK_URLS)
        .collect();
    if !locations.is_empty() {
        return Ok(ImportedLinks {
            urls: locations,
            kind: Some(ResourceKind::Dash),
        });
    }
    let mut files = Vec::new();
    collect_mpd_files(root, "", MpdAddressing::Direct, &mut seen, &mut files);
    if files.is_empty() {
        Err("DASH 清单里没有可单独下载的远程地址".into())
    } else {
        Ok(ImportedLinks {
            urls: files,
            kind: None,
        })
    }
}

#[derive(Clone, Copy)]
enum MpdAddressing<'a> {
    Direct,
    Segmented,
    SegmentBase(Option<&'a str>),
}

fn collect_mpd_files<'a>(
    scope: roxmltree::Node<'a, '_>,
    parent_url: &str,
    addressing: MpdAddressing<'a>,
    seen: &mut BTreeSet<String>,
    files: &mut Vec<String>,
) {
    let children = || {
        scope
            .children()
            .filter(|n| n.is_element() && n.tag_name().namespace() == scope.tag_name().namespace())
    };
    let resolved = children()
        .filter(|n| n.has_tag_name("BaseURL"))
        .find_map(|node| {
            let url = crate::media::resolve_http_uri(parent_url, node.text()?);
            let url = normalize_download_url(&url).ok()?;
            crate::net_policy::parse_url_authority(&url)?;
            Some(url)
        });
    let url = resolved.as_deref().unwrap_or(parent_url);
    let addressing = children()
        .find_map(|node| match node.tag_name().name() {
            "SegmentTemplate" | "SegmentList" => Some(MpdAddressing::Segmented),
            "SegmentBase" => {
                let inherited = match addressing {
                    MpdAddressing::SegmentBase(source) => source,
                    _ => None,
                };
                let source = node
                    .children()
                    .find(|child| {
                        child.has_tag_name("Initialization")
                            && child.tag_name().namespace() == node.tag_name().namespace()
                    })
                    .map(|init| init.attribute("sourceURL").unwrap_or_default())
                    .or(inherited);
                Some(MpdAddressing::SegmentBase(source))
            }
            _ => None,
        })
        .unwrap_or(addressing);
    if scope.has_tag_name("Representation") {
        let standalone = match addressing {
            MpdAddressing::Direct | MpdAddressing::SegmentBase(None) => true,
            MpdAddressing::SegmentBase(Some(source)) => {
                source.is_empty()
                    || crate::http_engine::same_http_resource(
                        url,
                        &crate::media::resolve_http_uri(url, source),
                    )
            }
            MpdAddressing::Segmented => false,
        };
        let has_file_path = url
            .split(['?', '#'])
            .next()
            .and_then(|base| base.split_once("://"))
            .and_then(|(_, rest)| rest.split_once('/'))
            .is_some_and(|(_, path)| !path.is_empty() && !path.ends_with('/'));
        if standalone && has_file_path && !is_segment_url(url) {
            if let Ok(file) = normalize_download_url(url) {
                if seen.insert(file.clone()) {
                    files.push(file);
                }
            }
        }
        return;
    }
    let child_tags: &[&str] = match scope.tag_name().name() {
        "Period" => &["AdaptationSet", "Representation"],
        "AdaptationSet" => &["Representation"],
        _ => &["Period"],
    };
    for child in children().filter(|n| child_tags.contains(&n.tag_name().name())) {
        if files.len() >= MAX_LINK_URLS {
            break;
        }
        collect_mpd_files(child, url, addressing, seen, files);
    }
}

fn extract_html_urls(text: &str) -> Result<Vec<String>, String> {
    let links = crate::harvest_html(text, "https://hls-downloader.invalid/");
    let urls: Vec<_> = links
        .into_iter()
        .map(|item| item.url)
        .filter(|url| !url.to_ascii_lowercase().contains("hls-downloader.invalid"))
        .take(MAX_LINK_URLS)
        .collect();
    if urls.is_empty() {
        let collected = collect_absolute_urls(text);
        if collected.is_empty() {
            Err("网页文件里没有可下载的远程链接".into())
        } else {
            Ok(collected)
        }
    } else {
        Ok(urls)
    }
}

fn collect_absolute_urls(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while cursor < bytes.len() {
        let Some(rel_colon) = text[cursor..].find(':') else {
            break;
        };
        let colon = cursor + rel_colon;
        let mut scheme_start = colon;
        while scheme_start > cursor
            && (bytes[scheme_start - 1].is_ascii_alphanumeric()
                || matches!(bytes[scheme_start - 1], b'+' | b'-' | b'.'))
        {
            scheme_start -= 1;
        }
        let valid_left_boundary = scheme_start == 0
            || !(bytes[scheme_start - 1].is_ascii_alphanumeric()
                || matches!(bytes[scheme_start - 1], b'+' | b'-' | b'.'));
        let scheme = &text[scheme_start..colon];
        let has_valid_scheme =
            valid_left_boundary && !scheme.is_empty() && bytes[scheme_start].is_ascii_alphabetic();
        let is_hierarchical = has_valid_scheme && text[colon..].starts_with("://");
        let is_magnet = has_valid_scheme
            && scheme.eq_ignore_ascii_case("magnet")
            && text[colon..].starts_with(":?");
        if !is_hierarchical && !is_magnet {
            cursor = colon + 1;
            continue;
        }
        let prefix_len = (colon - scheme_start) + if is_hierarchical { 3 } else { 2 };
        let slice = &text[scheme_start..];
        let end = slice
            .find(|ch: char| {
                ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '"' | '\'')
            })
            .unwrap_or(slice.len());
        let supported = is_magnet
            || scheme.eq_ignore_ascii_case("https")
            || scheme.eq_ignore_ascii_case("http")
            || scheme.eq_ignore_ascii_case("ftps")
            || scheme.eq_ignore_ascii_case("ftp")
            || scheme.eq_ignore_ascii_case("sftp");
        if supported && end > prefix_len {
            let raw = slice[..end].trim_end_matches(['.', ',', ')', ';', ']']);
            if let Ok(url) = normalize_download_url(raw) {
                if seen.insert(url.clone()) {
                    found.push(url);
                    if found.len() >= MAX_LINK_URLS {
                        return found;
                    }
                }
            }
        }
        cursor = scheme_start + end.max(prefix_len);
    }
    found
}

fn normalize_download_url(raw: &str) -> Result<String, String> {
    let url = raw
        .trim()
        .trim_start_matches('\u{feff}')
        .trim_matches('"')
        .trim_matches('\'')
        .to_string();
    if url.is_empty() || url.chars().any(|ch| ch.is_control()) {
        return Err("link is empty".into());
    }
    if !crate::http_engine::remote_resource_url_allowed(&url) {
        return Err("unsupported link scheme".into());
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("magnet:") {
        if !lower.contains("xt=") {
            return Err("magnet link is incomplete".into());
        }
        return Ok(url);
    }
    for scheme in ["http://", "https://", "ftp://", "ftps://", "sftp://"] {
        if lower.starts_with(scheme) {
            let host = url
                .get(scheme.len()..)
                .unwrap_or("")
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("");
            if host.is_empty() {
                return Err("unsupported link scheme".into());
            }
            return Ok(url);
        }
    }
    Err("unsupported link scheme".into())
}

fn path_suffix(url: &str) -> String {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .unwrap_or("");
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn is_segment_url(url: &str) -> bool {
    matches!(
        path_suffix(url).as_str(),
        ".ts" | ".m4s" | ".cmfv" | ".cmfa"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn mpd_import_uses_media_addresses_and_decodes_xml_entities() {
        let xml = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
          <Location>https://cdn.test:invalid/manifest</Location>
          <BaseURL>local/</BaseURL><BaseURL>https://cdn.test:invalid/files/</BaseURL>
          <BaseURL>https://cdn.test/files/</BaseURL>
          <Period><BaseURL>   </BaseURL><AdaptationSet>
          <Representation><BaseURL>movie.mp4?a=1&amp;b=2</BaseURL></Representation>
          <Representation><SegmentTemplate media="https://cdn.test/$Number$.m4s"/></Representation>
          </AdaptationSet><Representation><BaseURL>https://edge.test</BaseURL></Representation>
          <Representation><BaseURL>trailer.mp4</BaseURL></Representation></Period></MPD>"#;
        assert_eq!(
            extract_mpd_links(xml).unwrap().urls,
            [
                "https://cdn.test/files/movie.mp4?a=1&b=2",
                "https://cdn.test/files/trailer.mp4"
            ]
        );
        let protected = xml.replace("<Period>", r#"<Period><ContentProtection value="cenc"/>"#);
        assert!(extract_mpd_links(&protected).unwrap_err().contains("DRM"));
    }

    #[test]
    fn mpd_import_skips_segment_base_with_separate_initialization() {
        let xml = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"><Period>
          <BaseURL>https://cdn.test/v/</BaseURL>
          <SegmentBase><Initialization sourceURL="head.mp4" range="0-49"/></SegmentBase>
          <AdaptationSet>
            <Representation><BaseURL>body.mp4</BaseURL><SegmentBase/></Representation>
            <Representation><BaseURL>ranged.mp4</BaseURL>
              <SegmentBase><Initialization range="0-99"/></SegmentBase>
            </Representation>
            <Representation><BaseURL>same.mp4?sig=1</BaseURL>
              <SegmentBase><Initialization sourceURL="https://CDN.test:443/v/same.mp4" range="0-99"/></SegmentBase>
            </Representation>
            <Representation><BaseURL>case.mp4?part=1</BaseURL>
              <SegmentBase><Initialization sourceURL="Case.mp4?part=1"/></SegmentBase>
            </Representation>
            <Representation><BaseURL>query.mp4?part=1</BaseURL>
              <SegmentBase><Initialization sourceURL="query.mp4?part=2"/></SegmentBase>
            </Representation>
          </AdaptationSet>
          <Representation><BaseURL>local.mp4</BaseURL>
            <SegmentBase><Initialization sourceURL="local-head.mp4"/></SegmentBase>
          </Representation>
        </Period></MPD>"#;
        assert_eq!(
            extract_mpd_links(xml).unwrap().urls,
            [
                "https://cdn.test/v/ranged.mp4",
                "https://cdn.test/v/same.mp4?sig=1"
            ]
        );
    }

    #[test]
    fn internet_shortcut_reads_url() {
        let text = "[InternetShortcut]\r\nURL=https://cdn.test/a.bin\r\n";
        assert_eq!(
            extract_download_urls(text, "url").unwrap(),
            vec!["https://cdn.test/a.bin".to_string()]
        );
        assert!(
            extract_download_urls("[InternetShortcut]\nURL=javascript:alert(1)\n", "url").is_err()
        );
        assert!(extract_download_urls(
            "[InternetShortcut]\nURL=https://cdn.test/a.bin\tHost: evil\n",
            "url"
        )
        .is_err());
    }

    #[test]
    fn magnet_file_reads_first_link() {
        let text = "magnet:?xt=urn:btih:abc&dn=demo\n";
        assert_eq!(
            extract_download_urls(text, "magnet").unwrap()[0],
            "magnet:?xt=urn:btih:abc&dn=demo"
        );
    }

    #[test]
    fn exported_url_lists_import_all_links_or_fail_without_truncation() {
        let text = (0..MAX_TEXT_URLS)
            .map(|index| format!("https://cdn.test/{index}\r\n"))
            .collect::<String>();
        for extension in ["txt", "urls"] {
            let urls = extract_download_urls(&text, extension).unwrap();
            assert_eq!(urls.len(), MAX_TEXT_URLS);
            assert_eq!(urls.last().unwrap(), "https://cdn.test/999");
            assert!(
                extract_download_urls(&format!("{text}https://cdn.test/extra"), extension).is_err()
            );
        }
    }

    #[test]
    fn master_playlist_prefers_variant_m3u8() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nhttps://cdn.test/hi.m3u8\n";
        assert_eq!(
            extract_download_urls(text, "m3u8").unwrap(),
            vec!["https://cdn.test/hi.m3u8".to_string()]
        );
    }

    #[test]
    fn media_playlist_of_segments_is_rejected() {
        let text = "#EXTM3U\n#EXTINF:4,\nhttps://cdn.test/1.ts\n#EXTINF:4,\nhttps://cdn.test/2.ts\n#EXTINF:4,\nhttps://cdn.test/3.ts\n";
        let error = extract_download_urls(text, "m3u8").unwrap_err();
        assert!(error.contains("本地分片"));
    }

    #[test]
    fn utf16_bom_controls_link_file_endianness() {
        let text = "https://cdn.test/A.bin\n";
        let mut little = vec![0xff, 0xfe];
        let mut big = vec![0xfe, 0xff];
        for unit in text.encode_utf16() {
            little.extend_from_slice(&unit.to_le_bytes());
            big.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_link_bytes(&little), text);
        assert_eq!(decode_link_bytes(&big), text);
    }

    #[test]
    fn case_distinct_urls_are_not_collapsed() {
        let text = "https://cdn.test/A.bin\nhttps://cdn.test/a.bin\n";
        assert_eq!(extract_download_urls(text, "txt").unwrap().len(), 2);
        assert_eq!(collect_absolute_urls(text).len(), 2);
    }

    #[test]
    fn file_scheme_is_case_insensitive() {
        let lower = decode_local_path("file:///tmp/demo%20file.txt");
        assert_eq!(decode_local_path("FILE:///tmp/demo%20file.txt"), lower);
        assert_eq!(decode_local_path("FiLe:///tmp/demo%20file.txt"), lower);
    }

    #[test]
    fn remote_http_is_not_a_local_source() {
        assert!(expand_source("https://cdn.test/a.bin").unwrap().is_none());
    }

    #[test]
    fn local_url_file_expands() {
        let dir = std::env::temp_dir().join(format!("v6-link-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("clip.url");
        fs::write(&path, "[InternetShortcut]\nURL=https://cdn.test/clip.mp4\n").unwrap();
        let links = expand_source(&path.to_string_lossy()).unwrap().unwrap();
        assert_eq!(links.urls, ["https://cdn.test/clip.mp4"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn local_media_reports_unsupported_import_at_any_size() {
        let dir = std::env::temp_dir().join(format!("v7-media-link-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut mp4 = b"\0\0\0\x18ftypisom\0\0\x02\0isommp41".to_vec();
        for (name, data) in [
            ("small.mp4", mp4.as_slice()),
            ("renamed", mp4.as_slice()),
            ("small.webm", b"\x1a\x45\xdf\xa3\x9f"),
            ("small.WAV", b"RIFF\x24\0\0\0WAVE"),
        ] {
            let path = dir.join(name);
            fs::write(&path, data).unwrap();
            assert_eq!(
                expand_source(&path.to_string_lossy()).unwrap_err(),
                UNSUPPORTED_MEDIA_IMPORT,
                "{name}"
            );
        }
        mp4.resize(MAX_LINK_FILE_BYTES as usize + 1, 0);
        let path = dir.join("large.mp4");
        fs::write(&path, mp4).unwrap();
        assert_eq!(
            expand_source(&path.to_string_lossy()).unwrap_err(),
            UNSUPPORTED_MEDIA_IMPORT
        );
        let path = dir.join("large.m2ts");
        fs::write(&path, vec![0; MAX_LINK_FILE_BYTES as usize + 1]).unwrap();
        assert_eq!(
            expand_source(&path.to_string_lossy()).unwrap_err(),
            UNSUPPORTED_MEDIA_IMPORT
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_link_text_keeps_existing_import_and_size_limits() {
        let dir = std::env::temp_dir().join(format!("v7-text-link-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let url = "https://cdn.test/clip.mp4";
        let text = format!("{url}\r\n");
        let mut large_text = text.clone();
        large_text.extend(std::iter::repeat_n(' ', MAX_LINK_FILE_BYTES as usize));
        for extension in ["txt", "mp4"] {
            let path = dir.join(format!("links.{extension}"));
            fs::write(&path, &text).unwrap();
            assert_eq!(
                expand_source(&path.to_string_lossy())
                    .unwrap()
                    .unwrap()
                    .urls,
                vec![url]
            );
            fs::write(&path, &large_text).unwrap();
            assert_eq!(
                expand_source(&path.to_string_lossy()).unwrap_err(),
                "link file is empty or too large"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 批量的 Hot Path 需要有耗时上限，否则一次"整页粘贴"的复杂度回退不会有人发现。
    ///
    /// `collect_absolute_urls` 是线性扫（6 个协议前缀各扫一遍 + BTreeSet 去重），
    /// 实测 5MB 量级文本在毫秒级跑完。这里报出数字并给一个**宽**上限：
    /// 数字本身要能看到（性能回归才有可对照的基线），上限故意放宽到秒级，
    /// 免得测试机上负载波动让测试flake。
    #[test]
    fn scanning_a_page_sized_clipboard_has_a_documented_budget() {
        let text = page_sized_text(5 * 1024 * 1024);
        let started = Instant::now();
        let urls = collect_absolute_urls(&text);
        let took = started.elapsed();
        println!(
            "clipboard_scan_5mb_amount={} urls={} took_ms={:.2}",
            text.len(),
            urls.len(),
            took.as_secs_f64() * 1000.0
        );
        assert_eq!(
            urls.len(),
            MAX_LINK_URLS,
            "上限 100 条必须仍然生效，否则批量粘贴会灌满任务表"
        );
        assert!(
            took < Duration::from_secs(10),
            "5MB 剪贴板扫描超过 10s（耗时 {took:?}）——线性扫很可能被改成了二次扫"
        );
    }

    /// 最坏情况：整块文本里**一条**合格链接都没有。
    /// 密集链接那种会在凑满 100 条后提前返回（实测只扫了约 5% 就退出），
    /// 而这里每个前缀都要扫完 5MB——复杂度若被改成二次，这里第一个爆。
    #[test]
    fn scanning_a_linkless_page_sized_clipboard_has_a_documented_budget() {
        let mut text = page_sized_text(5 * 1024 * 1024);
        // 把 50 个候选 URL 全换成不可识别的东西，凑不满 100 条 => 不会提前返回
        for link in [
            "https://cdn.test/",
            "javascript:void(0)",
            "ftp://",
            "magnet:?dn=x",
            "relative/path/file.mp4",
        ] {
            text = text.replace(link, "notalink");
        }
        text = text.replace("seg ", "seg-");
        let started = Instant::now();
        let urls = collect_absolute_urls(&text);
        let took = started.elapsed();
        println!(
            "linkless_scan_5mb_amount={} urls={} took_ms={:.2}",
            text.len(),
            urls.len(),
            took.as_secs_f64() * 1000.0
        );
        assert!(
            urls.len() < MAX_LINK_URLS,
            "这块文本本该凑不满 100 条（实际 {}）——构造失效，上限提前返回就不是最坏情况了",
            urls.len()
        );
        assert!(
            took < Duration::from_secs(10),
            "5MB 无链接文本扫描超过 10s（耗时 {took:?}）——线性扫很可能被改成了二次扫"
        );
    }

    #[test]
    fn sftp_and_embedded_query_urls_do_not_spawn_ghost_links() {
        let text = concat!(
            "sftp://user:pass@sftp.example/files/a.bin\n",
            "ftps://user:pass@ftps.example/files/b.bin\n",
            "https://a.test/dl?next=https://b.test/x&fallback=http://c.test/y\n",
            "custom+https://evil.example/payload.bin\n",
            "ws://socket.example/live?origin=https://ignored.example/room\n",
            "<a href='https://cdn.example/clip.mp4'>clip</a>\n",
        );
        assert_eq!(
            collect_absolute_urls(text),
            vec![
                "sftp://user:pass@sftp.example/files/a.bin".to_string(),
                "ftps://user:pass@ftps.example/files/b.bin".to_string(),
                "https://a.test/dl?next=https://b.test/x&fallback=http://c.test/y".to_string(),
                "https://cdn.example/clip.mp4".to_string(),
            ]
        );
    }

    /// 拼一块"页面源码"体量的文本：绝大部分是噪声，候选 URL 稀疏。
    /// 这是最坏情况（`MAX_LINK_URLS` 触发不了提前返回，必须扫完整块）。
    fn page_sized_text(target: usize) -> String {
        let mut text = String::with_capacity(target);
        let mut i = 0usize;
        while text.len() < target {
            if i.is_multiple_of(50) {
                text.push_str(&format!(
                    "<li><a href=\"https://cdn.test/{i}/file.mp4\">seg {i}</a></li>\n"
                ));
            } else {
                text.push_str(
                    "<div class=\"row\"><span>metadata</span><script>var x=1</script></div>\n",
                );
            }
            i += 1;
        }
        text
    }
}
