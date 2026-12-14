use crate::{ResourceKind, StreamVariant};

pub fn classify_url(url: &str) -> ResourceKind {
    let lower = url
        .split('#')
        .next()
        .unwrap_or(url)
        .trim()
        .to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    if lower.ends_with(".metalink") || lower.ends_with(".meta4") {
        ResourceKind::File
    } else if lower.starts_with("sftp://") {
        ResourceKind::Sftp
    } else if lower.starts_with("ftp://") || lower.starts_with("ftps://") {
        ResourceKind::Ftp
    } else if path.ends_with(".m3u8") || lower.contains("vnd.apple.mpegurl") {
        ResourceKind::Hls
    } else if path.ends_with(".mpd") || lower.contains("dash+xml") {
        ResourceKind::Dash
    } else {
        ResourceKind::File
    }
}

fn is_http_resource_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

pub fn kind_label(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Hls => "HLS 点播",
        ResourceKind::Live => "HLS 直播",
        ResourceKind::Dash => "DASH",
        ResourceKind::Ftp => "FTP",
        ResourceKind::Sftp => "SFTP",
        ResourceKind::File => "普通文件",
    }
}

pub fn probe_url(url: &str) -> Result<(ResourceKind, String, Vec<StreamVariant>), String> {
    let (kind, label, variants, _) = probe_with_harvest(url)?;
    Ok((kind, label, variants))
}

pub fn probe_with_harvest(
    url: &str,
) -> Result<
    (
        ResourceKind,
        String,
        Vec<StreamVariant>,
        Vec<crate::HarvestLink>,
    ),
    String,
> {
    probe_with_harvest_context(url, &Default::default(), "", None)
}

pub fn probe_with_harvest_context(
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    selection: Option<&crate::TaskSpec>,
) -> Result<
    (
        ResourceKind,
        String,
        Vec<StreamVariant>,
        Vec<crate::HarvestLink>,
    ),
    String,
> {
    let url = url.trim();
    if url.is_empty() {
        return Err("请输入链接".into());
    }
    if !crate::http_engine::remote_resource_url_allowed(url) {
        return Err("链接协议不受支持".into());
    }
    let _network = crate::http_engine::set_media_network_scope(Some(
        crate::http_engine::entry_network_scope(url, proxy),
    ));
    let inspect = |playlist| {
        crate::media::with_media_headers(url, headers, || {
            crate::media::inspect_hls(playlist, headers, proxy, selection)
        })
    };
    let mut dynamic_dash = false;
    let mut kind = classify_url(url);
    let mut variants = Vec::new();
    let mut harvest = Vec::new();
    if matches!(kind, ResourceKind::Hls | ResourceKind::Live) {
        let (status, body, final_url) = crate::http_engine::fetch_manifest_bytes(
            url,
            headers,
            proxy,
            true,
            crate::media::MAX_MANIFEST_BYTES,
        )
        .map_err(|error| error.to_string())?;
        if status != 200 && status != 206 {
            return Err(format!("识别播放列表失败 HTTP {status}"));
        }
        let playlist = crate::media::parse_playlist(&String::from_utf8_lossy(&body), &final_url)?;
        (kind, variants) = inspect(playlist)?;
    } else if kind == ResourceKind::Dash {
        let (status, body, final_url) = crate::http_engine::fetch_manifest_bytes(
            url,
            headers,
            proxy,
            true,
            crate::media::MAX_MANIFEST_BYTES,
        )
        .map_err(|error| error.to_string())?;
        if status != 200 && status != 206 {
            return Err(format!("识别 DASH 失败 HTTP {status}"));
        }
        let manifest = crate::media::parse_mpd(&String::from_utf8_lossy(&body), &final_url)?;
        dynamic_dash = manifest.dynamic;
        variants = crate::media::representation_choices(&manifest);
        variants.extend(crate::media::dash_audio_choices(&manifest));
    } else if kind == ResourceKind::File && is_http_resource_url(url) {
        match crate::http_engine::fetch_manifest_bytes(
            url,
            headers,
            proxy,
            true,
            crate::media::MAX_MANIFEST_BYTES,
        ) {
            Ok((status, body, final_url)) if status == 200 || status == 206 => {
                let text = String::from_utf8_lossy(&body);
                if text.contains("#EXTM3U") {
                    if let Ok(playlist) = crate::media::parse_playlist(&text, &final_url) {
                        (kind, variants) = inspect(playlist)?;
                    }
                } else if text.contains("<MPD") || text.contains("urn:mpeg:dash") {
                    if let Ok(manifest) = crate::media::parse_mpd(&text, &final_url) {
                        kind = ResourceKind::Dash;
                        dynamic_dash = manifest.dynamic;
                        variants = crate::media::representation_choices(&manifest);
                        variants.extend(crate::media::dash_audio_choices(&manifest));
                    }
                }
                if kind == ResourceKind::File && looks_html(&text) {
                    harvest = crate::harvest_html(&text, &final_url);
                }
            }
            Ok(_) => {}
            Err(error) => {
                let msg = error.to_string();
                if is_probe_security_error(&msg) {
                    return Err(msg);
                }
            }
        }
    }
    let kind_name = if dynamic_dash {
        "DASH 直播"
    } else {
        kind_label(kind)
    };
    let label = if !harvest.is_empty() {
        format!("页面 · {} 个链接", harvest.len())
    } else if variants.is_empty() {
        kind_name.to_string()
    } else {
        let audio = variants.iter().filter(|item| item.kind == "audio").count();
        let mut parts = vec![kind_name.to_string()];
        if variants.len() > audio {
            parts.push(format!("{} 个画质", variants.len() - audio));
        }
        if audio > 0 {
            parts.push(format!("{audio} 条音轨"));
        }
        parts.join(" · ")
    };
    Ok((kind, label, variants, harvest))
}

pub(crate) fn is_probe_security_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("允许的域名")
        || msg.contains("代理")
        || lower.contains("private network")
        || lower.contains("permitted network")
        || lower.contains("punycode")
        || lower.contains("disallowed")
        || lower.contains("redirect")
        || lower.contains("local host")
        || lower.contains("not configured")
        || lower.contains("proxy")
}

fn looks_html(text: &str) -> bool {
    let start = text
        .get(..512.min(text.len()))
        .unwrap_or(text)
        .to_ascii_lowercase();
    start.contains("<html")
        || start.contains("<!doctype")
        || start.contains("href=")
        || start.contains("<a ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_schemes() {
        assert_eq!(classify_url("https://cdn/a.m3u8"), ResourceKind::Hls);
        assert_eq!(classify_url("https://cdn/a.mpd"), ResourceKind::Dash);
        assert_eq!(
            classify_url("https://cdn/a.torrent?token=signed#download"),
            ResourceKind::File
        );
        assert_eq!(classify_url("sftp://nas/a.bin"), ResourceKind::Sftp);
        assert_eq!(classify_url("https://cdn/a.zip"), ResourceKind::File);
        assert_eq!(kind_label(ResourceKind::Hls), "HLS 点播");
        assert!(looks_html(
            "<!doctype html><a href=\"https://x/a.bin\">x</a>"
        ));
        assert!(!looks_html("PK\u{3}\u{4}binary"));
        assert!(is_http_resource_url("http://cdn.test/opaque"));
        assert!(is_http_resource_url("HTTPS://cdn.test/opaque"));
        assert!(!is_http_resource_url("ftp://cdn.test/opaque"));
        assert!(probe_url("javascript:alert(1)").is_err());
        assert!(probe_url("file:///C:/Windows/win.ini").is_err());
        assert!(probe_url("ms-msdt:foo").is_err());
    }

    #[test]
    fn hls_probe_follows_the_media_playlist_for_opaque_and_named_urls() {
        fn response(body: &str) -> String {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000\ntrack\n";
        for (path, master_first, end, expected) in [
            ("archive.m3u8", false, "", ResourceKind::Live),
            ("channel", true, "", ResourceKind::Live),
            (
                "live/master.m3u8",
                true,
                "#EXT-X-ENDLIST",
                ResourceKind::Hls,
            ),
            ("live", false, "#EXT-X-ENDLIST", ResourceKind::Hls),
        ] {
            let media = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.ts\n{end}\n");
            let mut responses = Vec::new();
            if master_first {
                responses.push(response(master));
            }
            responses.push(response(&media));
            let (origin, server) = crate::http_engine::serve_redirect_test_responses(responses);
            let (kind, _, variants) = probe_url(&format!("{origin}/{path}")).unwrap();
            assert_eq!(kind, expected);
            assert_eq!(!variants.is_empty(), master_first);
            server.join().unwrap();
        }
    }

    #[test]
    fn query_values_do_not_reclassify_the_resource_path() {
        assert_eq!(
            classify_url("https://cdn/movie.m3u8#?live=1"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/file#application/dash+xml"),
            ResourceKind::File
        );
        assert_eq!(
            classify_url("https://cdn/file.mp4?next=https://edge/live.m3u8"),
            ResourceKind::File
        );
        assert_eq!(
            classify_url("https://cdn/file.mp4?manifest=clip.mpd"),
            ResourceKind::File
        );
        assert_eq!(
            classify_url("https://cdn/movie.m3u8?token=live-session"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/live/channel.m3u8?token=session"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/movie.m3u8?live=1"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/movie.m3u8?live=false"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/archive.m3u8.txt"),
            ResourceKind::File
        );
        assert_eq!(
            classify_url("https://cdn/manifest.mpd.json"),
            ResourceKind::File
        );
        assert_eq!(
            classify_url("https://cdn/opaque?content_type=application/vnd.apple.mpegurl&live=1"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/opaque?content_type=application/vnd.apple.mpegurl"),
            ResourceKind::Hls
        );
    }

    #[test]
    fn live_url_labels_do_not_override_playlist_detection() {
        assert_eq!(
            classify_url("https://live.example.com/movie.m3u8"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/deliver/movie.m3u8"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/olive/movie.m3u8"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/live/channel.m3u8"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/events/live.m3u8"),
            ResourceKind::Hls
        );
        assert_eq!(
            classify_url("https://cdn/events/my-live-stream.m3u8"),
            ResourceKind::Hls
        );
    }
}
