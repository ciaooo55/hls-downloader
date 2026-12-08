//! Manifest.

use super::*;

pub(super) fn sidx_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or("truncated SIDX field")?;
    Ok(u32::from_be_bytes(
        value.try_into().map_err(|_| "truncated SIDX field")?,
    ))
}

pub(super) fn parse_sidx(bytes: &[u8], file_offset: u64) -> Result<Vec<(ByteRange, f64)>, String> {
    if bytes.len() as u64 > MAX_SIDX_BYTES {
        return Err("DASH SIDX exceeds index byte limit".into());
    }
    let mut cursor = 0;
    while cursor < bytes.len() {
        let header = bytes
            .get(cursor..cursor + 8)
            .ok_or("truncated SIDX box header")?;
        let short_size = sidx_u32(header, 0)?;
        let (size, header_size) = match short_size {
            0 => return Err("unbounded SIDX box size".into()),
            1 => (
                (u64::from(sidx_u32(bytes, cursor + 8)?) << 32)
                    | u64::from(sidx_u32(bytes, cursor + 12)?),
                16,
            ),
            size => (u64::from(size), 8),
        };
        if size < header_size as u64 || size > (bytes.len() - cursor) as u64 {
            return Err("invalid or truncated SIDX box size".into());
        }
        let end = cursor + size as usize;
        if &header[4..8] != b"sidx" {
            cursor = end;
            continue;
        }
        let payload = &bytes[cursor + header_size..end];
        let flags = sidx_u32(payload, 0)?;
        let version = flags >> 24;
        if version > 1 || flags & 0x00ff_ffff != 0 {
            return Err("unsupported SIDX version or flags".into());
        }
        let timescale = sidx_u32(payload, 8)?;
        if timescale == 0 {
            return Err("invalid SIDX timescale".into());
        }
        let (first_offset, count_offset) = if version == 0 {
            (u64::from(sidx_u32(payload, 16)?), 22)
        } else {
            (
                (u64::from(sidx_u32(payload, 20)?) << 32) | u64::from(sidx_u32(payload, 24)?),
                30,
            )
        };
        let count_bytes = payload
            .get(count_offset..count_offset + 2)
            .ok_or("truncated SIDX reference count")?;
        let count = u16::from_be_bytes([count_bytes[0], count_bytes[1]]) as usize;
        if count == 0 {
            return Err("empty SIDX references".into());
        }
        let entries = &payload[count_offset + 2..];
        if entries.len() != count * 12 {
            return Err("invalid SIDX reference table length".into());
        }
        // first_offset is relative to the end of this box, not the requested
        // index range. A range can contain preceding or trailing boxes.
        let mut start = file_offset
            .checked_add(end as u64)
            .and_then(|offset| offset.checked_add(first_offset))
            .ok_or("SIDX offset overflow")?;
        let mut segments = Vec::with_capacity(count);
        for entry in entries.as_chunks::<12>().0 {
            let reference = sidx_u32(entry, 0)?;
            if reference & 0x8000_0000 != 0 {
                return Err("unsupported hierarchical SIDX reference".into());
            }
            let length = u64::from(reference & 0x7fff_ffff);
            let duration = sidx_u32(entry, 4)?;
            if length == 0 || duration == 0 {
                return Err("empty SIDX media reference".into());
            }
            let next = start
                .checked_add(length)
                .ok_or("SIDX media offset overflow")?;
            segments.push((
                ByteRange { start, length },
                f64::from(duration) / f64::from(timescale),
            ));
            start = next;
        }
        return Ok(segments);
    }
    Err("DASH index contains no SIDX box".into())
}

pub(super) fn expand_segment_base(
    track: &mut Representation,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
) -> Result<(), String> {
    let Some(range) = track.index_range else {
        return Ok(());
    };
    if range.length > MAX_SIDX_BYTES {
        return Err("DASH SIDX exceeds index byte limit".into());
    }
    if read_control(control) != "run" {
        return Err(control_stop_error(control));
    }
    let bytes = crate::http_engine::fetch_index_bytes_range(
        &track.base_url,
        headers,
        proxy,
        range.start,
        range.length,
        control,
    )
    .map_err(|error| error.to_string())?;
    let segments = parse_sidx(&bytes, range.start)?;
    if track.base_url.len().saturating_mul(segments.len()) > crate::media::MAX_EXPANDED_MEDIA_BYTES
    {
        return Err("DASH SIDX exceeds URL byte budget".into());
    }
    track.media = vec![track.base_url.clone(); segments.len()];
    track.media_ranges = segments.iter().map(|(range, _)| Some(*range)).collect();
    track.media_durations = segments.into_iter().map(|(_, duration)| duration).collect();
    track.index_range = None;
    Ok(())
}

pub(super) fn parse_byte_range(value: &str) -> Result<ByteRange, String> {
    let (start, end) = value.split_once('-').ok_or("invalid DASH byte range")?;
    if start.is_empty()
        || end.is_empty()
        || !start.bytes().chain(end.bytes()).all(|b| b.is_ascii_digit())
    {
        return Err("invalid DASH byte range".into());
    }
    let start = start
        .parse::<u64>()
        .map_err(|_| "invalid DASH byte range")?;
    let length = end
        .parse::<u64>()
        .ok()
        .and_then(|end| end.checked_sub(start))
        .and_then(|n| n.checked_add(1))
        .ok_or("invalid DASH byte range")?;
    Ok(ByteRange { start, length })
}

pub fn parse_mpd(xml: &str, base: &str) -> Result<DashManifest, String> {
    parse_mpd_at(xml, base, local_clock()?)
}

/// The local wall clock in Unix seconds.
pub(super) fn local_clock() -> Result<f64, String> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs_f64())
}

const UTC_TIMING_DIRECT: [&str; 2] = [
    "urn:mpeg:dash:utc:direct:2014",
    "urn:mpeg:dash:utc:direct:2012",
];
const UTC_TIMING_HTTP: [&str; 4] = [
    "urn:mpeg:dash:utc:http-xsdate:2014",
    "urn:mpeg:dash:utc:http-xsdate:2012",
    "urn:mpeg:dash:utc:http-iso:2014",
    "urn:mpeg:dash:utc:http-iso:2012",
];
const UTC_TIMING_RESPONSE_BYTES: u64 = 4096;

/// Server clock minus local clock, from the first usable `UTCTiming` of the
/// MPD: `direct` carries the time, `http-xsdate` / `http-iso` name a URL
/// that answers with it. Any other scheme, or a failure, keeps the local
/// clock (offset 0), as the live edge did before.
pub(super) fn utc_timing_offset(
    xml: &str,
    base: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
) -> f64 {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return 0.0;
    };
    let timings = document
        .root_element()
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "UTCTiming");
    for timing in timings {
        let scheme = timing.attribute("schemeIdUri").unwrap_or_default().trim();
        let value = timing.attribute("value").unwrap_or_default().trim();
        if value.is_empty() {
            continue;
        }
        let offset = if UTC_TIMING_DIRECT.contains(&scheme) {
            let local = local_clock().ok();
            crate::media::parse_rfc3339_seconds(value)
                .zip(local)
                .map(|(server, local)| server - local)
        } else if UTC_TIMING_HTTP.contains(&scheme) {
            // A value may list several URLs separated by spaces.
            value.split_whitespace().find_map(|url| {
                let url = crate::media::resolve_http_uri(base, url);
                let before = local_clock().ok()?;
                let (status, body, _) =
                    fetch_manifest_bytes(&url, headers, proxy, false, UTC_TIMING_RESPONSE_BYTES)
                        .ok()?;
                let after = local_clock().ok()?;
                if status != 200 {
                    return None;
                }
                let server = crate::media::parse_rfc3339_seconds(std::str::from_utf8(&body).ok()?)?;
                Some(server - (before + after) / 2.0)
            })
        } else {
            None
        };
        if let Some(offset) = offset.filter(|offset| offset.is_finite()) {
            return offset;
        }
    }
    0.0
}

pub(super) fn parse_mpd_at(xml: &str, base: &str, now: f64) -> Result<DashManifest, String> {
    parse_mpd_with_url_budget(xml, base, now, crate::media::MAX_EXPANDED_MEDIA_BYTES)
}

pub(super) fn parse_mpd_with_url_budget(
    xml: &str,
    base: &str,
    now: f64,
    url_budget: usize,
) -> Result<DashManifest, String> {
    parse_mpd_for_recording(xml, base, now, url_budget, &[])
}

pub(super) fn has_drm_content_protection(root: roxmltree::Node<'_, '_>) -> bool {
    const DRM_MARKERS: [&str; 15] = [
        "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
        "9a04f079-9840-4286-ab92-e65be0885f95",
        "79f0049a-4098-8642-ab92-e65be0885f95",
        "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
        "29701fe4-3cc7-4a34-8c5b-ae90c7439a47",
        "e2719d58-a985-b3c9-781a-b030af78d30e",
        "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b",
        "3d5e6d35-9b9a-41e8-b843-dd3c6e72c42c",
        "widevine",
        "playready",
        "fairplay",
        "clearkey",
        "wiseplay",
        "chinadrm",
        "china-drm",
    ];
    for node in root.descendants().filter(|node| {
        node.is_element()
            && node
                .tag_name()
                .name()
                .eq_ignore_ascii_case("ContentProtection")
    }) {
        let explicit_none = node.attributes().any(|attr| {
            attr.name().eq_ignore_ascii_case("value")
                && attr.value().trim().eq_ignore_ascii_case("none")
        });
        for attr in node.attributes() {
            let name = attr.name();
            let val_trimmed = attr.value().trim();
            if (name.eq_ignore_ascii_case("default_KID")
                || name.to_ascii_lowercase().ends_with(":default_kid"))
                && !val_trimmed.is_empty()
            {
                return true;
            }
            let lower = val_trimmed.to_ascii_lowercase();
            if DRM_MARKERS.iter().any(|marker| lower.contains(marker)) {
                return true;
            }
            if name.eq_ignore_ascii_case("schemeIdUri")
                && lower == "urn:mpeg:dash:mp4protection:2011"
                && !explicit_none
            {
                return true;
            }
            if name.eq_ignore_ascii_case("value")
                && matches!(lower.as_str(), "cenc" | "cbcs" | "cens" | "cbc1")
            {
                return true;
            }
        }
        for child in node
            .descendants()
            .skip(1)
            .filter(|child| child.is_element())
        {
            let tag = child.tag_name().name();
            if tag.eq_ignore_ascii_case("pssh") || tag.eq_ignore_ascii_case("pro") {
                return true;
            }
            if let Some(text) = child.text() {
                let lower = text.to_ascii_lowercase();
                if lower.contains("skd://")
                    || DRM_MARKERS.iter().any(|marker| lower.contains(marker))
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn parse_mpd_document(xml: &str) -> Result<roxmltree::Document<'_>, String> {
    let document = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )
    .map_err(|error| format!("invalid DASH XML: {error}"))?;
    let root = document.root_element();
    if !root.tag_name().name().eq_ignore_ascii_case("MPD") {
        return Err("not a DASH manifest".into());
    }
    if has_drm_content_protection(root) {
        return Err(
            "检测到受 DRM 加密保护的流媒体（Widevine/PlayReady），不支持直接解密下载".into(),
        );
    }
    Ok(document)
}

pub(super) fn parse_mpd_for_recording(
    xml: &str,
    base: &str,
    now: f64,
    mut url_budget: usize,
    cursors: &[LiveTrackCursor],
) -> Result<DashManifest, String> {
    let document = parse_mpd_document(xml)?;
    let root = document.root_element();
    let dynamic = root.attribute("type") == Some("dynamic");
    let periods: Vec<_> = root
        .children()
        .filter(|node| mpd_element(*node, "Period", root))
        .collect();
    let period_durations = period_durations(&periods, root);
    let availability_info = if dynamic {
        parse_availability_start_time(root)?
    } else {
        None
    };
    let public_only = public_entry(base);
    let mut representations = Vec::new();
    let mut live_segment_budget = 20_000;
    let mut expired_periods = HashSet::new();
    let mut before_start_window_periods = HashSet::new();
    let mut active_window_periods = HashSet::new();
    let mut presentation_window = None;
    for node in root
        .descendants()
        .filter(|node| mpd_element(*node, "Representation", root))
    {
        let period = node
            .ancestors()
            .find(|node| mpd_element(*node, "Period", root));
        let set = node
            .ancestors()
            .find(|node| mpd_element(*node, "AdaptationSet", root));
        let period_index = period
            .and_then(|period| periods.iter().position(|item| *item == period))
            .unwrap_or(0);
        let period_duration = period_durations.get(period_index).copied().flatten();
        let id = node.attribute("id").unwrap_or("0").to_string();
        let bandwidth = node
            .attribute("bandwidth")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let height = node
            .attribute("height")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let inherited = |key: &str| {
            node.attribute(key)
                .or_else(|| set.and_then(|set| set.attribute(key)))
                .unwrap_or_default()
                .to_string()
        };
        let mime = node
            .attribute("mimeType")
            .filter(|value| !value.is_empty())
            .or_else(|| set.and_then(|set| set.attribute("mimeType")))
            .unwrap_or_default()
            .to_string();
        // 每层只取直接子节点，避免把相邻 Representation 的 CDN 地址串到当前轨道。
        let scopes = [Some(root), period, set, Some(node)];
        let mut base_url = base.to_string();
        for scope in scopes.into_iter().flatten() {
            if let Some(child) = mpd_child(scope, "BaseURL") {
                let value: String = child
                    .children()
                    .filter(|node| node.is_text())
                    .filter_map(|node| node.text())
                    .collect();
                base_url = resolve(&base_url, &value);
                validate_media_target(public_only, &base_url)?;
                if base_url.is_empty() {
                    return Err("invalid DASH BaseURL".into());
                }
            }
        }
        let mut segment_lists = Vec::new();
        let mut templates = Vec::new();
        let mut segment_bases = Vec::new();
        for scope in scopes.into_iter().rev().flatten() {
            if let Some(list) = mpd_child(scope, "SegmentList") {
                if templates.is_empty() && segment_bases.is_empty() {
                    segment_lists.push(list);
                    continue;
                }
                break;
            }
            if let Some(template) = mpd_child(scope, "SegmentTemplate") {
                if !segment_bases.is_empty() || !segment_lists.is_empty() {
                    break;
                }
                templates.push(template);
            }
            if let Some(base) = mpd_child(scope, "SegmentBase") {
                if !templates.is_empty() || !segment_lists.is_empty() {
                    break;
                }
                segment_bases.push(base);
            }
        }
        let template_attr = |key: &str| {
            templates
                .iter()
                .find_map(|template| template.attribute(key))
        };
        let list_attr = |key: &str| segment_lists.iter().find_map(|list| list.attribute(key));
        let has_timeline = templates
            .iter()
            .any(|template| mpd_child(*template, "SegmentTimeline").is_some());
        let index_range = segment_bases
            .iter()
            .find_map(|base| base.attribute("indexRange"))
            .map(parse_byte_range)
            .transpose()?;
        if segment_bases
            .iter()
            .any(|base| mpd_child(*base, "RepresentationIndex").is_some())
        {
            return Err("unsupported external DASH RepresentationIndex".into());
        }
        let whole_file = !segment_bases.is_empty() && index_range.is_none();
        let initialization = segment_lists
            .iter()
            .find_map(|list| mpd_child(*list, "Initialization"))
            .or_else(|| {
                segment_bases
                    .iter()
                    .find_map(|base| mpd_child(*base, "Initialization"))
            });
        let init_range = initialization
            .and_then(|node| node.attribute("range"))
            .map(parse_byte_range)
            .transpose()?;
        let init = if let Some(initialization) = initialization {
            let source = initialization.attribute("sourceURL").unwrap_or("");
            Some(if source.is_empty() {
                base_url.clone()
            } else {
                resolve(&base_url, source)
            })
        } else {
            template_attr("initialization")
                .or_else(|| node.attribute("initialization"))
                .map(|value| {
                    apply_template(value, &id, 0, 0, bandwidth)
                        .map(|expanded| resolve(&base_url, &expanded))
                })
                .transpose()?
        };
        if let Some(uri) = &init {
            validate_media_target(public_only, uri)?;
        }
        if init_range.is_some() && init.as_ref().is_none_or(|url| url.is_empty()) {
            return Err("invalid DASH initialization URL".into());
        }
        // SegmentURL 的 media 是显式地址，不能当作 SegmentTemplate 重复展开。
        let media_template = if !segment_lists.is_empty() {
            None
        } else {
            template_attr("media")
        };
        let mut media = Vec::new();
        let mut media_ranges = Vec::new();
        let mut media_durations = Vec::new();
        let mut media_presentation_starts = Vec::new();
        let mut live_end = None;
        let content_type = inherited("contentType");
        let codecs = inherited("codecs");
        let rep_kind = track_kind(&Representation {
            id: id.clone(),
            height,
            mime: mime.clone(),
            codecs: codecs.clone(),
            content_type: content_type.clone(),
            ..Default::default()
        });
        if let Some(template) = media_template {
            if dynamic && !has_timeline {
                let mut start = Some(0.0);
                for (index, period) in periods.iter().enumerate().take(period_index + 1) {
                    start = period
                        .attribute("start")
                        .and_then(parse_duration_seconds)
                        .or(start);
                    if index < period_index {
                        start = start
                            .zip(period_durations[index])
                            .map(|(start, duration)| start + duration);
                    }
                }
                let start = start.ok_or("dynamic DASH requires a resolvable Period start")?;
                let window = match presentation_window {
                    Some(window) => window,
                    None => {
                        let window = live_presentation_window(root, now, None)?;
                        presentation_window = Some(window);
                        window
                    }
                };
                let current_period = period.map(DashPeriod::from_node).unwrap_or(DashPeriod {
                    id: None,
                    start: None,
                });
                let track_cursors: Vec<&LiveTrackCursor> = cursors
                    .iter()
                    .filter(|cursor| cursor.effective_kind() == rep_kind)
                    .collect();
                let recording_period = track_cursors
                    .iter()
                    .any(|cursor| cursor.period.same_as(&current_period));
                let after_recording = !recording_period
                    && track_cursors.iter().any(|cursor| {
                        periods
                            .iter()
                            .position(|node| DashPeriod::from_node(*node).same_as(&cursor.period))
                            .map_or_else(
                                || {
                                    cursor
                                        .end
                                        .or(cursor.period.start)
                                        .is_some_and(|position| start >= position)
                                },
                                |index| period_index > index,
                            )
                    });
                let window = if after_recording && window.expired_before.is_none() {
                    LivePresentationWindow { start, ..window }
                } else {
                    window
                };
                if period_duration.is_some_and(|duration| start + duration <= window.start)
                    && (window.expired_before.is_some() || !recording_period)
                {
                    before_start_window_periods.insert(period_index);
                    if window.expired_before.is_some_and(|cutoff| {
                        period_duration.is_some_and(|duration| start + duration <= cutoff)
                    }) {
                        expired_periods.insert(period_index);
                    }
                } else {
                    active_window_periods.insert(period_index);
                }
                let cursor = track_cursors
                    .iter()
                    .copied()
                    .find(|cursor| cursor.matches(&current_period, &id, &mime))
                    .and_then(|cursor| cursor.end);
                let window = LivePresentationWindow {
                    start: cursor.map_or(window.start, |end| {
                        window.expired_before.map_or(end, |cutoff| end.max(cutoff))
                    }),
                    continuing: cursor.is_some() || after_recording,
                    ..window
                };
                let (expanded, end) = expand_live_duration(
                    window,
                    &templates,
                    template,
                    &base_url,
                    &id,
                    bandwidth,
                    start,
                    period_duration,
                    &mut media_durations,
                    &mut media_presentation_starts,
                    &mut live_segment_budget,
                    &mut url_budget,
                )?;
                media.extend(expanded);
                live_end = end;
            } else {
                let mut resolved_start = Some(0.0);
                for (idx, p_node) in periods.iter().enumerate().take(period_index + 1) {
                    resolved_start = p_node
                        .attribute("start")
                        .and_then(parse_duration_seconds)
                        .or(resolved_start);
                    if idx < period_index {
                        resolved_start = resolved_start
                            .zip(period_durations[idx])
                            .map(|(s, d)| s + d);
                    }
                }
                let period_start = period
                    .and_then(|p| p.attribute("start"))
                    .and_then(parse_duration_seconds)
                    .or(resolved_start)
                    .unwrap_or(0.0);
                let timeline_live = if dynamic && has_timeline {
                    if let Some((ast, declared_depth)) = availability_info {
                        let edge = now - ast;
                        if !edge.is_finite() {
                            return Err("invalid dynamic DASH clock".into());
                        }
                        if let Some(depth) = declared_depth {
                            let cutoff = edge - depth;
                            if period_duration.is_some_and(|dur| period_start + dur <= cutoff) {
                                expired_periods.insert(period_index);
                                before_start_window_periods.insert(period_index);
                            }
                        }
                        let ato = templates
                            .iter()
                            .find_map(|t| t.attribute("availabilityTimeOffset"))
                            .and_then(|v| v.trim().parse::<f64>().ok())
                            .filter(|v| v.is_finite())
                            .unwrap_or(0.0);
                        let availability_offset = -ato;
                        let raw_end = now - ast - period_start - availability_offset;
                        let cutoff_in_period =
                            declared_depth.map(|depth| (edge - depth) - period_start);
                        Some((
                            raw_end,
                            (raw_end > 0.0).then_some(raw_end.max(0.0)),
                            cutoff_in_period,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if expired_periods.contains(&period_index)
                    || timeline_live.is_some_and(|(raw_end, _, _)| raw_end <= 0.0)
                {
                    // Either the entire Period expired out of timeShiftBufferDepth
                    // or this future Period has not reached availabilityStartTime + period_start.
                } else {
                    let live_clip = timeline_live.and_then(|(_, live_win, cutoff)| {
                        live_win.map(|win| TimelineLiveClip {
                            period_start,
                            live_end: win,
                            cutoff_in_period: cutoff,
                        })
                    });
                    let (expanded, end) = expand_timeline(
                        &templates,
                        template,
                        &base_url,
                        (&id, bandwidth),
                        period_duration.filter(|_| !dynamic || has_timeline),
                        live_clip,
                        &mut media_durations,
                        &mut media_presentation_starts,
                        &mut url_budget,
                    )?;
                    media.extend(expanded);
                    live_end = end;
                    active_window_periods.insert(period_index);
                }
            }
            media_ranges.resize(media.len(), None);
        }
        let list = segment_lists
            .iter()
            .copied()
            .find(|list| {
                list.children()
                    .any(|child| mpd_element(child, "SegmentURL", root))
            })
            .unwrap_or(node);
        for child in list
            .children()
            .filter(|child| mpd_element(*child, "SegmentURL", root))
        {
            let range = child
                .attribute("mediaRange")
                .map(parse_byte_range)
                .transpose()?;
            if let Some(source) = child.attribute("media").or(range.map(|_| "")) {
                let url = if source.is_empty() && range.is_some() {
                    base_url.clone()
                } else {
                    resolve(&base_url, source)
                };
                if url.is_empty() {
                    return Err("invalid DASH segment URL".into());
                }
                consume_url_budget(&url, &mut url_budget)?;
                media.push(url);
                media_ranges.push(range);
            }
        }
        let whole_file = whole_file && media.is_empty();
        let (init, init_range) = if whole_file {
            // SegmentBase 没有 indexRange 时整份 BaseURL 就是一个分片；同址的
            // Initialization 已包含在整文件里，不能重复拼接。
            consume_url_budget(&base_url, &mut url_budget)?;
            media.push(base_url.clone());
            media_ranges.push(None);
            if let Some(seconds) = period_duration.filter(|value| value.is_finite() && *value > 0.0)
            {
                media_durations = vec![seconds];
            }
            if init
                .as_deref()
                .is_some_and(|url| crate::http_engine::same_http_resource(&base_url, url))
            {
                (None, None)
            } else {
                (init, init_range)
            }
        } else {
            (init, init_range)
        };
        if !segment_lists.is_empty() {
            let duration = list_attr("duration").and_then(|value| value.parse::<f64>().ok());
            let timescale = list_attr("timescale")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(1.0);
            for key in ["presentationTimeOffset", "startNumber"] {
                if list_attr(key).is_some_and(|value| value.parse::<u64>().is_err()) {
                    return Err(format!("invalid DASH SegmentList {key}"));
                }
            }
            if timescale <= 0.0 || !timescale.is_finite() {
                return Err("invalid DASH SegmentList timescale".into());
            }
            if let Some(seconds) = duration
                .map(|duration| duration / timescale)
                .filter(|value| value.is_finite() && *value > 0.0)
            {
                media_durations = vec![seconds; media.len()];
            }
        }
        consume_url_budget(&base_url, &mut url_budget)?;
        for uri in &media {
            validate_media_target(public_only, uri)?;
        }
        if let Some(url) = &init {
            consume_url_budget(url, &mut url_budget)?;
        }
        if let Some(template) = media_template {
            consume_url_budget(template, &mut url_budget)?;
        }
        representations.push(Representation {
            id,
            bandwidth,
            height,
            mime,
            lang: inherited("lang"),
            codecs,
            content_type,
            label: inherited("label"),
            media_template: media_template.map(str::to_owned),
            base_url,
            init: init.filter(|url| !url.is_empty()),
            init_range,
            index_range,
            media,
            media_ranges,
            media_durations,
            media_presentation_starts,
            live_end,
            period: period_index,
            init_markers: Vec::new(),
            period_markers: Vec::new(),
            whole_file,
        });
    }
    if representations.is_empty() {
        return Err("DASH manifest has no representations".into());
    }
    before_start_window_periods
        .retain(|index| expired_periods.contains(index) || !active_window_periods.contains(index));
    Ok(DashManifest {
        document_url: base.into(),
        dynamic,
        expired_periods,
        before_start_window_periods,
        period_count: periods.len(),
        periods: periods
            .iter()
            .map(|period| DashPeriod::from_node(*period))
            .collect(),
        representations,
        clock_offset: 0.0,
    })
}

pub(super) fn mpd_element(
    node: roxmltree::Node<'_, '_>,
    name: &str,
    scope: roxmltree::Node<'_, '_>,
) -> bool {
    node.is_element()
        && node.tag_name().name() == name
        && node.tag_name().namespace() == scope.tag_name().namespace()
}

pub(super) fn mpd_child<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    node.children()
        .find(|child| mpd_element(*child, name, node))
}

pub(super) fn resolve(base: &str, reference: &str) -> String {
    crate::media::resolve_http_uri(base, reference)
}

pub(super) fn minimum_update_period(xml: &str) -> Option<f64> {
    let document = roxmltree::Document::parse(xml).ok()?;
    document
        .root_element()
        .attribute("minimumUpdatePeriod")
        .and_then(parse_duration_seconds)
}

pub(super) fn parse_duration_seconds(value: &str) -> Option<f64> {
    let text = value.trim();
    if let Some(rest) = text.strip_prefix('P') {
        let mut total = 0.0;
        let mut number = String::new();
        let mut in_time = false;
        let mut has_component = false;
        for ch in rest.chars() {
            if ch == 'T' {
                in_time = true;
                continue;
            }
            if ch.is_ascii_digit() || ch == '.' {
                number.push(ch);
                continue;
            }
            let parsed = number.parse::<f64>().ok()?;
            number.clear();
            has_component = true;
            total += match (in_time, ch) {
                (false, 'Y') => parsed * 31_536_000.0,
                (false, 'M') => parsed * 2_592_000.0,
                (false, 'W') => parsed * 604_800.0,
                (false, 'D') => parsed * 86_400.0,
                (true, 'H') => parsed * 3600.0,
                (true, 'M') => parsed * 60.0,
                (true, 'S') => parsed,
                _ => return None,
            };
        }
        return (number.is_empty() && has_component && total.is_finite()).then_some(total);
    }
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}
