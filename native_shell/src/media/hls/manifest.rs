//! Manifest.

use super::*;

#[derive(Debug, Clone, PartialEq)]
pub struct Playlist {
    pub(super) document_url: String,
    pub(super) unfiltered_tail: Option<(u64, Option<u64>)>,
    pub is_master: bool,
    pub end_list: bool,
    pub media_sequence: u64,
    pub target_duration: f64,
    pub part_target: f64,
    pub map_uri: Option<String>,
    pub map_byterange: Option<(u64, u64)>,
    pub key: Option<MediaKey>,
    pub can_block_reload: bool,
    pub skipped_segments: u64,
    pub variants: Vec<Variant>,
    pub segments: Vec<Segment>,
    pub renditions: Vec<Rendition>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rendition {
    pub kind: String,
    pub group_id: String,
    pub name: String,
    pub language: String,
    pub uri: Option<String>,
    pub default: bool,
    pub autoselect: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub bandwidth: u64,
    pub uri: String,
    pub codecs: String,
    pub resolution: (u32, u32),
    pub audio_group: String,
    pub subtitles_group: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub uri: String,
    pub media_sequence: u64,
    pub part_index: Option<u64>,
    pub key: Option<MediaKey>,
    pub init_map: Option<InitMap>,
    pub gap: bool,
    pub duration: f64,
    pub discontinuity: bool,
    pub(super) discontinuity_sequence: u64,
    pub byterange: Option<(u64, u64)>,
    pub is_part: bool,
    pub is_ad: bool,
    /// `EXT-X-PROGRAM-DATE-TIME` of this segment (Unix seconds), carried
    /// forward from the last tag by segment durations.
    pub(super) program_date_time: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InitMap {
    pub uri: String,
    pub byterange: Option<(u64, u64)>,
    pub key: Option<MediaKey>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaKey {
    pub method: String,
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

pub fn parse_playlist(text: &str, base: &str) -> Result<Playlist, String> {
    let public_only = public_entry(base);
    let resolve = |reference: &str| -> Result<String, String> {
        let url = crate::media::resolve_http_uri(base, reference);
        validate_media_target(public_only, &url)?;
        Ok(url)
    };
    let mut lines = text
        .trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
        .lines();
    if lines.next().map(str::trim) != Some("#EXTM3U") {
        return Err("not an HLS playlist".into());
    }
    let mut playlist = Playlist {
        document_url: base.into(),
        unfiltered_tail: None,
        is_master: false,
        end_list: false,
        media_sequence: 0,
        target_duration: 6.0,
        part_target: 0.0,
        map_uri: None,
        map_byterange: None,
        key: None,
        can_block_reload: false,
        skipped_segments: 0,
        variants: Vec::new(),
        segments: Vec::new(),
        renditions: Vec::new(),
    };
    let mut remaining_bytes = crate::media::MAX_EXPANDED_MEDIA_BYTES;
    let mut pending_bandwidth = 0u64;
    let mut pending_codecs = String::new();
    let mut pending_resolution = (0u32, 0u32);
    let mut pending_audio_group = String::new();
    let mut pending_subtitles_group = String::new();
    let mut pending_duration = 0.0;
    let mut pending_range: Option<(Option<u64>, u64)> = None;
    let mut media_range_ends = HashMap::new();
    let mut part_range_ends = HashMap::new();
    let mut map_range_ends = HashMap::new();
    let mut current_key: Option<MediaKey> = None;
    let mut current_map: Option<InitMap> = None;
    let mut complete_segments = 0u64;
    let mut part_index = 0u64;
    let mut discontinuity = false;
    let mut discontinuity_sequence = 0u64;
    let mut part_discontinuity = false;
    let mut pending_gap = false;
    let mut ads = AdBreaks::default();
    for raw in lines {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(value) = tag_value(line, "#EXT-X-TARGETDURATION:") {
            playlist.target_duration = parse_hls_duration(value)?;
        } else if let Some(value) = tag_value(line, "#EXT-X-MEDIA-SEQUENCE:") {
            playlist.media_sequence = value.parse().unwrap_or(0);
        } else if let Some(value) = tag_value(line, "#EXT-X-DISCONTINUITY-SEQUENCE:") {
            discontinuity_sequence = value.parse().unwrap_or(0);
        } else if let Some(attrs) = tag_value(line, "#EXT-X-SERVER-CONTROL:") {
            playlist.can_block_reload = attr_str(attrs, "CAN-BLOCK-RELOAD")
                .is_some_and(|value| value.eq_ignore_ascii_case("YES"));
        } else if let Some(attrs) = tag_value(line, "#EXT-X-SKIP:") {
            playlist.skipped_segments = attr_u64(attrs, "SKIPPED-SEGMENTS").unwrap_or(0);
        } else if let Some(attrs) = tag_value(line, "#EXT-X-PART-INF:") {
            playlist.part_target = attr_str(attrs, "PART-TARGET")
                .map(|value| parse_hls_duration(&value))
                .transpose()?
                .unwrap_or(0.0);
        } else if line == "#EXT-X-ENDLIST" {
            playlist.end_list = true;
        } else if line == "#EXT-X-DISCONTINUITY" {
            discontinuity = true;
            part_discontinuity = true;
            discontinuity_sequence = discontinuity_sequence.saturating_add(1);
        } else if line == "#EXT-X-GAP" {
            pending_gap = true;
        } else if let Some(value) = tag_value(line, "#EXT-X-PROGRAM-DATE-TIME:") {
            ads.program_date_time(value);
        } else if line.starts_with("#EXT-X-CUE-IN") {
            ads.cue_in();
        } else if let Some(value) = tag_value(line, "#EXT-X-CUE-OUT-CONT:") {
            ads.cue_out_cont(value);
        } else if line == "#EXT-X-CUE-OUT" {
            ads.cue_out("");
        } else if let Some(value) = tag_value(line, "#EXT-X-CUE-OUT:") {
            ads.cue_out(value);
        } else if let Some(attrs) = tag_value(line, "#EXT-X-DATERANGE:") {
            ads.date_range(attrs);
        } else if let Some(attrs) = tag_value(line, "#EXT-X-STREAM-INF:") {
            playlist.is_master = true;
            pending_bandwidth = attr_u64(attrs, "BANDWIDTH").unwrap_or(0);
            pending_codecs = attr_str(attrs, "CODECS").unwrap_or_default();
            pending_resolution =
                parse_resolution(&attr_str(attrs, "RESOLUTION").unwrap_or_default());
            pending_audio_group = attr_str(attrs, "AUDIO").unwrap_or_default();
            pending_subtitles_group = attr_str(attrs, "SUBTITLES").unwrap_or_default();
        } else if let Some(attrs) = tag_value(line, "#EXT-X-MAP:") {
            let uri = attr_str(attrs, "URI")
                .map(|uri| resolve(&uri))
                .transpose()?
                .filter(|uri| !uri.is_empty());
            let uri = uri.ok_or("HLS MAP 缺少有效 URI")?;
            if current_key.as_ref().is_some_and(|key| key.iv.is_none()) {
                return Err("AES-128 HLS MAP 缺少显式 IV".into());
            }
            let byterange = match attr_str(attrs, "BYTERANGE") {
                Some(value) => Some(resolve_byterange(
                    parse_byterange(&value)?,
                    &uri,
                    &mut map_range_ends,
                )?),
                None => {
                    map_range_ends.clear();
                    None
                }
            };
            playlist.map_uri = Some(uri.clone());
            playlist.map_byterange = byterange;
            current_map = Some(InitMap {
                uri,
                byterange,
                key: current_key.clone(),
            });
        } else if let Some(attrs) = tag_value(line, "#EXT-X-KEY:") {
            let method = attr_str(attrs, "METHOD").unwrap_or_default();
            if method.eq_ignore_ascii_case("NONE") {
                current_key = None;
                playlist.key = None;
                continue;
            }
            if !method.eq_ignore_ascii_case("AES-128") {
                return Err(format!("不支持的 HLS 加密方法: {method}"));
            }
            if let Some(format) = attr_str(attrs, "KEYFORMAT") {
                if !format.is_empty() && !format.eq_ignore_ascii_case("identity") {
                    return Err(format!("不支持 KEYFORMAT={format} / DRM 加密"));
                }
            }
            let key = MediaKey {
                method,
                uri: attr_str(attrs, "URI")
                    .map(|uri| resolve(&uri))
                    .transpose()?
                    .filter(|uri| !uri.is_empty())
                    .unwrap_or_default(),
                iv: attr_str(attrs, "IV")
                    .map(|hex| parse_iv(&hex))
                    .transpose()?,
            };
            if key.uri.is_empty() {
                return Err("AES-128 KEY 缺少有效 URI".into());
            }
            current_key = Some(key.clone());
            playlist.key = Some(key);
        } else if let Some(value) = tag_value(line, "#EXTINF:") {
            pending_duration = parse_hls_duration(value.split(',').next().unwrap_or(value))?;
        } else if let Some(value) = tag_value(line, "#EXT-X-BYTERANGE:") {
            pending_range = Some(parse_byterange(value)?);
        } else if let Some(attrs) = tag_value(line, "#EXT-X-PART:") {
            if let Some(uri) = attr_str(attrs, "URI") {
                let resolved = resolve(&uri)?;
                if resolved.is_empty() {
                    continue;
                }
                charge_segment(
                    &mut remaining_bytes,
                    &resolved,
                    current_key.as_ref(),
                    current_map.as_ref(),
                )?;
                playlist.segments.push(Segment {
                    uri: resolved.clone(),
                    media_sequence: playlist
                        .media_sequence
                        .saturating_add(playlist.skipped_segments)
                        .saturating_add(complete_segments),
                    part_index: Some(part_index),
                    key: current_key.clone(),
                    init_map: current_map.clone(),
                    gap: pending_gap
                        || attr_str(attrs, "GAP")
                            .is_some_and(|value| value.eq_ignore_ascii_case("YES")),
                    duration: attr_str(attrs, "DURATION")
                        .map(|value| parse_hls_duration(&value))
                        .transpose()?
                        .unwrap_or(0.0),
                    discontinuity: std::mem::take(&mut part_discontinuity),
                    discontinuity_sequence,
                    byterange: match attr_str(attrs, "BYTERANGE") {
                        Some(value) => Some(resolve_byterange(
                            parse_byterange(&value)?,
                            &resolved,
                            &mut part_range_ends,
                        )?),
                        None => {
                            part_range_ends.clear();
                            None
                        }
                    },
                    is_part: true,
                    is_ad: false,
                    program_date_time: None,
                });
                ads.part(playlist.segments.last().map_or(0.0, |part| part.duration));
                part_index = part_index.saturating_add(1);
            }
        } else if let Some(attrs) = tag_value(line, "#EXT-X-MEDIA:") {
            let default =
                attr_str(attrs, "DEFAULT").is_some_and(|value| value.eq_ignore_ascii_case("YES"));
            let autoselect = default
                || attr_str(attrs, "AUTOSELECT")
                    .is_some_and(|value| value.eq_ignore_ascii_case("YES"));
            let rendition = Rendition {
                kind: attr_str(attrs, "TYPE").unwrap_or_default(),
                group_id: attr_str(attrs, "GROUP-ID").unwrap_or_default(),
                name: attr_str(attrs, "NAME").unwrap_or_default(),
                language: attr_str(attrs, "LANGUAGE").unwrap_or_default(),
                uri: attr_str(attrs, "URI")
                    .map(|uri| resolve(&uri))
                    .transpose()?
                    .filter(|uri| !uri.is_empty()),
                default,
                autoselect,
            };
            remaining_bytes = remaining_bytes
                .checked_sub(
                    std::mem::size_of::<Rendition>()
                        + rendition.uri.as_ref().map_or(0, String::len),
                )
                .ok_or("HLS 清单展开超过长度上限")?;
            playlist.renditions.push(rendition);
        } else if !line.starts_with('#') {
            let uri = resolve(line)?;
            if uri.is_empty() {
                pending_bandwidth = 0;
                pending_codecs.clear();
                pending_resolution = (0, 0);
                pending_audio_group.clear();
                pending_subtitles_group.clear();
                pending_duration = 0.0;
                pending_range = None;
                discontinuity = false;
                part_discontinuity = false;
                pending_gap = false;
                continue;
            }
            if playlist.is_master || pending_bandwidth > 0 {
                playlist.is_master = true;
                remaining_bytes = remaining_bytes
                    .checked_sub(std::mem::size_of::<Variant>() + uri.len())
                    .ok_or("HLS 清单展开超过长度上限")?;
                playlist.variants.push(Variant {
                    bandwidth: pending_bandwidth,
                    uri,
                    codecs: pending_codecs.clone(),
                    resolution: pending_resolution,
                    audio_group: pending_audio_group.clone(),
                    subtitles_group: pending_subtitles_group.clone(),
                });
                pending_bandwidth = 0;
                pending_codecs.clear();
                pending_resolution = (0, 0);
                pending_audio_group.clear();
                pending_subtitles_group.clear();
            } else {
                let byterange = pending_range
                    .take()
                    .map(|range| resolve_byterange(range, &uri, &mut media_range_ends))
                    .transpose()?;
                if byterange.is_none() {
                    media_range_ends.clear();
                }
                charge_segment(
                    &mut remaining_bytes,
                    &uri,
                    current_key.as_ref(),
                    current_map.as_ref(),
                )?;
                playlist.segments.push(Segment {
                    is_ad: false,
                    program_date_time: None,
                    uri,
                    media_sequence: playlist
                        .media_sequence
                        .saturating_add(playlist.skipped_segments)
                        .saturating_add(complete_segments),
                    part_index: None,
                    key: current_key.clone(),
                    init_map: current_map.clone(),
                    gap: pending_gap,
                    duration: pending_duration,
                    discontinuity,
                    discontinuity_sequence,
                    byterange,
                    is_part: false,
                });
                ads.segment(pending_duration);
                pending_duration = 0.0;
                discontinuity = false;
                part_discontinuity = false;
                pending_gap = false;
                complete_segments = complete_segments.saturating_add(1);
                part_index = 0;
            }
        }
    }
    ads.finish(&mut playlist.segments);
    Ok(playlist)
}

/// Where a segment sits: seconds from the first segment of this playlist, and
/// its program date-time when the playlist carries one.
#[derive(Clone, Copy)]
struct Placement {
    offset: f64,
    date: Option<f64>,
}

/// An ad break as an interval: in playlist seconds, or in program date-time.
#[derive(Clone, Copy)]
enum AdSpan {
    Offset(f64, f64),
    Date(f64, f64),
}

/// A DATERANGE splice whose end is not known yet, waiting for its IN tag.
struct OpenSplice {
    id: String,
    start: Placement,
    start_date: Option<f64>,
}

/// Places every segment on the playlist's timeline and program date-time, and
/// collects the ad breaks that state where they end, so the segments inside
/// them can be marked. A break with no duration, end date or matching end tag
/// is not removed: cutting on a guess would drop programme content.
#[derive(Default)]
struct AdBreaks {
    /// Start of the next full segment, in playlist seconds.
    offset: f64,
    /// Program date-time of the next full segment.
    date: Option<f64>,
    /// Duration of the parts already listed for the next full segment.
    part_offset: f64,
    placements: Vec<Placement>,
    spans: Vec<AdSpan>,
    /// A CUE-OUT without a duration, kept only if a CUE-IN closes it.
    open_cue: Option<f64>,
    /// Index in `spans` of the CUE-OUT break a CUE-IN may end early.
    capped_cue: Option<usize>,
    open_splices: Vec<OpenSplice>,
    /// DATERANGE spans dated by START-DATE, placed once the program date-time is known.
    dated: Vec<(Placement, f64, f64)>,
}

/// Matching tolerance for segment boundaries, in seconds.
const AD_EPSILON: f64 = 0.05;

impl AdBreaks {
    fn here(&self) -> Placement {
        Placement {
            offset: self.offset,
            date: self.date,
        }
    }

    fn program_date_time(&mut self, value: &str) {
        self.date = crate::media::parse_rfc3339_seconds(value.trim());
    }

    fn part(&mut self, duration: f64) {
        self.placements.push(Placement {
            offset: self.offset + self.part_offset,
            date: self.date.map(|date| date + self.part_offset),
        });
        self.part_offset += duration.max(0.0);
    }

    fn segment(&mut self, duration: f64) {
        self.placements.push(self.here());
        let duration = duration.max(0.0);
        self.offset += duration;
        self.date = self.date.map(|date| date + duration);
        self.part_offset = 0.0;
    }

    fn cue_out(&mut self, value: &str) {
        let value = value.trim();
        let duration = value
            .strip_prefix("DURATION=")
            .unwrap_or(value)
            .split(',')
            .next()
            .and_then(|item| item.trim().parse::<f64>().ok())
            .or_else(|| attr_str(value, "DURATION").and_then(|item| item.parse().ok()))
            .filter(|duration| duration.is_finite() && *duration > 0.0);
        match duration {
            Some(duration) => {
                self.capped_cue = Some(self.spans.len());
                self.spans
                    .push(AdSpan::Offset(self.offset, self.offset + duration));
                self.open_cue = None;
            }
            None => self.open_cue = Some(self.offset),
        }
    }

    /// `#EXT-X-CUE-OUT-CONT` says a break is in progress: `ElapsedTime=5,Duration=30`
    /// or `5/30`. It matters when the window starts inside the break.
    fn cue_out_cont(&mut self, value: &str) {
        let in_break = self.open_cue.is_some()
            || self.capped_cue.is_some_and(|index| {
                matches!(self.spans[index], AdSpan::Offset(_, end) if end > self.offset + AD_EPSILON)
            });
        if in_break {
            return;
        }
        let (elapsed, duration) = match value.split_once('/') {
            Some((elapsed, duration)) => {
                (elapsed.trim().parse().ok(), duration.trim().parse().ok())
            }
            None => (
                attr_str(value, "ElapsedTime").and_then(|item| item.parse().ok()),
                attr_str(value, "Duration").and_then(|item| item.parse().ok()),
            ),
        };
        let remaining = duration.map(|duration: f64| duration - elapsed.unwrap_or(0.0));
        match remaining.filter(|remaining| remaining.is_finite() && *remaining > 0.0) {
            Some(remaining) => {
                self.capped_cue = Some(self.spans.len());
                self.spans
                    .push(AdSpan::Offset(self.offset, self.offset + remaining));
            }
            None => self.open_cue = Some(self.offset),
        }
    }

    fn cue_in(&mut self) {
        if let Some(start) = self.open_cue.take() {
            self.spans.push(AdSpan::Offset(start, self.offset));
        }
        if let Some(index) = self.capped_cue.take() {
            if let AdSpan::Offset(start, end) = self.spans[index] {
                self.spans[index] = AdSpan::Offset(start, end.min(self.offset));
            }
        }
    }

    fn date_range(&mut self, attrs: &str) {
        let number = |key: &str| {
            attr_str(attrs, key)
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
        };
        let id = attr_str(attrs, "ID").unwrap_or_default();
        let start_date = attr_str(attrs, "START-DATE")
            .and_then(|value| crate::media::parse_rfc3339_seconds(&value));
        let end_date = attr_str(attrs, "END-DATE")
            .and_then(|value| crate::media::parse_rfc3339_seconds(&value));
        let stated = number("DURATION")
            .or_else(|| start_date.zip(end_date).map(|(start, end)| end - start))
            .filter(|length| *length > 0.0);
        let interstitial =
            attr_str(attrs, "CLASS").is_some_and(|class| class == "com.apple.hls.interstitial");
        if interstitial {
            // The primary content skipped by an interstitial is its resume offset,
            // which defaults to its duration.
            let length = number("X-RESUME-OFFSET")
                .or(stated)
                .or_else(|| number("PLANNED-DURATION"));
            if let Some(length) = length.filter(|length| *length > 0.0) {
                self.add_dated(self.here(), start_date, length);
            }
            return;
        }
        if attr_str(attrs, "SCTE35-OUT").is_some() {
            match stated.or_else(|| number("PLANNED-DURATION").filter(|length| *length > 0.0)) {
                Some(length) => self.add_dated(self.here(), start_date, length),
                None if !id.is_empty() => self.open_splices.push(OpenSplice {
                    id,
                    start: self.here(),
                    start_date,
                }),
                None => {}
            }
            return;
        }
        if attr_str(attrs, "SCTE35-IN").is_none() || id.is_empty() {
            return;
        }
        let Some(index) = self.open_splices.iter().position(|open| open.id == id) else {
            return;
        };
        let open = self.open_splices.remove(index);
        match stated {
            Some(length) => self.add_dated(open.start, open.start_date, length),
            None => {
                let end = match (open.start_date.or(open.start.date), start_date) {
                    (Some(start), Some(end)) => end - start,
                    _ => self.offset - open.start.offset,
                };
                if end > 0.0 {
                    self.add_dated(open.start, open.start_date, end);
                }
            }
        }
    }

    fn add_dated(&mut self, at: Placement, start_date: Option<f64>, length: f64) {
        match start_date {
            Some(start) => self.dated.push((at, start, length)),
            None => self
                .spans
                .push(AdSpan::Offset(at.offset, at.offset + length)),
        }
    }

    fn finish(mut self, segments: &mut [Segment]) {
        let dated_playlist = self
            .placements
            .iter()
            .any(|placement| placement.date.is_some());
        for (at, start, length) in std::mem::take(&mut self.dated) {
            // START-DATE needs program date-times to place it; without them the
            // tag's own position is the best statement of where the break starts.
            self.spans.push(if dated_playlist {
                AdSpan::Date(start, start + length)
            } else {
                AdSpan::Offset(at.offset, at.offset + length)
            });
        }
        for (segment, placement) in segments.iter_mut().zip(&self.placements) {
            segment.program_date_time = placement.date;
            segment.is_ad = self.spans.iter().any(|span| match *span {
                AdSpan::Offset(start, end) => {
                    placement.offset >= start - AD_EPSILON && placement.offset < end - AD_EPSILON
                }
                AdSpan::Date(start, end) => placement
                    .date
                    .is_some_and(|date| date >= start - AD_EPSILON && date < end - AD_EPSILON),
            });
        }
    }
}

pub fn select_variant_for<'a>(
    playlist: &'a Playlist,
    preferred_bandwidth: u64,
    preferred_height: u32,
    preferred_variant_id: &str,
) -> Option<&'a Variant> {
    if !preferred_variant_id.is_empty() {
        let resolved = crate::media::resolve_http_uri(&playlist.document_url, preferred_variant_id);
        let variants = &playlist.variants;
        if let Some(exact) = variants
            .iter()
            .find(|v| v.uri == preferred_variant_id)
            .or_else(|| variants.iter().find(|v| v.uri == resolved))
        {
            return Some(exact);
        }
        if let Some(target) = variant_origin_path(&resolved) {
            let mut best = None;
            let mut score = None;
            for variant in variants
                .iter()
                .filter(|v| variant_origin_path(&v.uri).as_ref() == Some(&target))
            {
                let distance = (
                    if preferred_bandwidth > 0 {
                        variant.bandwidth.abs_diff(preferred_bandwidth)
                    } else {
                        0
                    },
                    if preferred_height > 0 {
                        variant.resolution.1.abs_diff(preferred_height)
                    } else {
                        0
                    },
                );
                if score.is_none_or(|previous| distance < previous) {
                    best = Some(variant);
                    score = Some(distance);
                } else if score == Some(distance) {
                    best = None;
                }
            }
            if best.is_some() {
                return best;
            }
        }
    }
    if preferred_bandwidth > 0 {
        return playlist.variants.iter().min_by_key(|variant| {
            (
                u8::from(is_audio_only(variant)),
                variant.bandwidth.abs_diff(preferred_bandwidth),
            )
        });
    }
    if preferred_height > 0 {
        return playlist.variants.iter().min_by_key(|variant| {
            let height = if variant.resolution.1 == 0 {
                u32::MAX
            } else {
                variant.resolution.1.abs_diff(preferred_height)
            };
            (
                u8::from(is_audio_only(variant)),
                height,
                u64::MAX - variant.bandwidth,
            )
        });
    }
    playlist.variants.iter().max_by_key(|variant| {
        (
            u8::from(!is_audio_only(variant)),
            variant.resolution.1,
            variant.resolution.0,
            variant.bandwidth,
        )
    })
}

pub(super) fn variant_origin_path(uri: &str) -> Option<(String, String)> {
    let clean = uri.split(['?', '#']).next()?;
    let (_, authority_path) = clean.split_once("://")?;
    let origin = crate::http_engine::request_origin(clean);
    let path = authority_path
        .find('/')
        .map_or("/", |i| &authority_path[i..]);
    (!origin.is_empty()).then(|| (origin, crate::harvest::normalize_url_path(path)))
}

pub(super) fn is_audio_only(variant: &Variant) -> bool {
    let codecs = variant.codecs.to_ascii_lowercase();
    codecs.starts_with("mp4a")
        || (variant.resolution == (0, 0)
            && codecs.contains("mp4a")
            && !codecs.contains("avc")
            && !codecs.contains("hvc"))
}

pub fn variant_choices(playlist: &Playlist) -> Vec<crate::StreamVariant> {
    let mut choices: Vec<_> = playlist
        .variants
        .iter()
        .filter(|variant| !is_audio_only(variant))
        .map(|variant| crate::StreamVariant {
            label: variant_label(variant),
            bandwidth: variant.bandwidth,
            height: variant.resolution.1,
            kind: "video".into(),
            name: String::new(),
        })
        .collect();
    if choices.is_empty() {
        choices = playlist
            .variants
            .iter()
            .map(|variant| crate::StreamVariant {
                label: variant_label(variant),
                bandwidth: variant.bandwidth,
                height: variant.resolution.1,
                kind: "video".into(),
                name: String::new(),
            })
            .collect();
    }
    choices.sort_by_key(|item| (u64::MAX - item.bandwidth, item.height));
    choices
}

pub fn audio_choices(playlist: &Playlist) -> Vec<crate::StreamVariant> {
    let has_external_audio = playlist
        .renditions
        .iter()
        .any(|item| item.kind.eq_ignore_ascii_case("AUDIO") && item.uri.is_some());
    if !has_external_audio {
        return Vec::new();
    }
    let mut choices: Vec<_> = playlist
        .renditions
        .iter()
        .filter(|item| {
            item.kind.eq_ignore_ascii_case("AUDIO")
                && (item.uri.is_some() || !item.name.is_empty() || !item.language.is_empty())
        })
        .map(|item| crate::StreamVariant {
            label: if item.language.is_empty() {
                item.name.clone()
            } else if item.name.is_empty() {
                item.language.clone()
            } else {
                format!("{} · {}", item.name, item.language)
            },
            bandwidth: 0,
            height: 0,
            kind: "audio".into(),
            name: item.name.clone(),
        })
        .collect();
    choices.sort_by_key(|item| item.label.clone());
    choices
}

pub(super) fn variant_label(variant: &Variant) -> String {
    let height = if variant.resolution.1 > 0 {
        format!("{}p", variant.resolution.1)
    } else {
        "自适应".into()
    };
    if variant.bandwidth >= 1_000_000 {
        format!(
            "{height} · {:.1} Mbps",
            variant.bandwidth as f64 / 1_000_000.0
        )
    } else if variant.bandwidth > 0 {
        format!("{height} · {} kbps", variant.bandwidth / 1000)
    } else {
        height
    }
}

pub fn select_audio_track<'a>(
    playlist: &'a Playlist,
    variant: &Variant,
    preferred: &str,
) -> Option<&'a Rendition> {
    if variant.audio_group.is_empty() {
        return None;
    }
    let mut tracks: Vec<&Rendition> = playlist
        .renditions
        .iter()
        .filter(|item| {
            item.kind.eq_ignore_ascii_case("AUDIO") && item.group_id == variant.audio_group
        })
        .collect();
    tracks.sort_by_key(|item| {
        (
            !item.default,
            !item.autoselect,
            item.language.clone(),
            item.name.clone(),
        )
    });
    let preferred = preferred.trim();
    if !preferred.is_empty() {
        if let Some(hit) = tracks
            .iter()
            .copied()
            .find(|item| item.name.eq_ignore_ascii_case(preferred))
            .or_else(|| {
                tracks
                    .iter()
                    .copied()
                    .find(|item| item.language.eq_ignore_ascii_case(preferred))
            })
        {
            return Some(hit);
        }
    }
    tracks.into_iter().next()
}

pub fn select_subtitles(playlist: &Playlist, variant: &Variant) -> Vec<Rendition> {
    if variant.subtitles_group.is_empty() {
        return Vec::new();
    }
    let mut tracks: Vec<Rendition> = playlist
        .renditions
        .iter()
        .filter(|item| {
            item.kind.eq_ignore_ascii_case("SUBTITLES")
                && item.group_id == variant.subtitles_group
                && item.uri.is_some()
        })
        .cloned()
        .collect();
    tracks.sort_by_key(|item| {
        (
            !item.default,
            !item.autoselect,
            item.language.clone(),
            item.name.clone(),
        )
    });
    tracks
}

pub(super) fn apply_ad_policy(playlist: &mut Playlist, enabled: bool) {
    if !enabled {
        return;
    }
    if playlist.segments.iter().any(|segment| segment.is_ad) {
        playlist.unfiltered_tail = playlist
            .segments
            .last()
            .map(|segment| (segment.media_sequence, segment.part_index));
    }
    let mut kept = Vec::new();
    let mut pending_gap = false;
    let mut pending_part_gap = false;
    for mut segment in playlist.segments.drain(..) {
        if segment.is_ad {
            pending_gap = true;
            pending_part_gap = true;
            continue;
        }
        if segment.is_part {
            if pending_part_gap {
                segment.discontinuity = true;
                pending_part_gap = false;
            }
        } else if pending_gap {
            segment.discontinuity = true;
            pending_gap = false;
            pending_part_gap = false;
        }
        kept.push(segment);
    }
    playlist.segments = kept;
}

pub(super) fn parse_byterange(value: &str) -> Result<(Option<u64>, u64), String> {
    let mut parts = value.split('@');
    let length = parts
        .next()
        .and_then(|item| item.trim().parse::<u64>().ok())
        .filter(|length| *length > 0)
        .ok_or_else(|| format!("无效 BYTERANGE: {value}"))?;
    let offset = match parts.next() {
        Some(item) => Some(
            item.trim()
                .parse::<u64>()
                .map_err(|_| format!("无效 BYTERANGE: {value}"))?,
        ),
        None => None,
    };
    if parts.next().is_some() {
        return Err(format!("无效 BYTERANGE: {value}"));
    }
    Ok((offset, length))
}

pub(super) fn resolve_byterange(
    range: (Option<u64>, u64),
    uri: &str,
    previous_ends: &mut HashMap<String, u64>,
) -> Result<(u64, u64), String> {
    let (offset, length) = range;
    let offset = offset
        .or_else(|| previous_ends.get(uri).copied())
        .ok_or_else(|| "BYTERANGE 缺少起始偏移".to_string())?;
    let end = offset
        .checked_add(length)
        .ok_or_else(|| "BYTERANGE 超出范围".to_string())?;
    // An implicit offset follows the immediately preceding range of this kind.
    previous_ends.clear();
    previous_ends.insert(uri.to_string(), end);
    Ok((offset, length))
}

pub(super) fn tag_value<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.strip_prefix(prefix)
}

pub(super) fn attr_str(attrs: &str, key: &str) -> Option<String> {
    let mut start = 0;
    let mut quoted = false;
    for (index, ch) in attrs.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch == ',' && !quoted {
            if let Some(value) = attr_part_value(&attrs[start..index], key) {
                return Some(value);
            }
            start = index + ch.len_utf8();
        }
    }
    if let Some(value) = attr_part_value(&attrs[start..], key) {
        return Some(value);
    }
    None
}

pub(super) fn attr_part_value(part: &str, key: &str) -> Option<String> {
    let (name, value) = part.split_once('=')?;
    if name.trim() != key {
        return None;
    }
    Some(value.trim().trim_matches('"').to_string())
}

pub(super) fn attr_u64(attrs: &str, key: &str) -> Option<u64> {
    attr_str(attrs, key)?.parse().ok()
}

pub(super) fn charge_segment(
    remaining: &mut usize,
    uri: &str,
    key: Option<&MediaKey>,
    map: Option<&InitMap>,
) -> Result<(), String> {
    let key_size = |key: &MediaKey| key.uri.len() + key.method.len();
    let bytes = std::mem::size_of::<Segment>()
        + uri.len()
        + key.map_or(0, key_size)
        + map.map_or(0, |map| {
            map.uri.len() + map.key.as_ref().map_or(0, key_size)
        });
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or("HLS 清单展开超过长度上限")?;
    Ok(())
}

pub(super) fn parse_hls_duration(value: &str) -> Result<f64, String> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|duration| duration.is_finite() && *duration >= 0.0)
        .ok_or_else(|| "无效 HLS 时长".into())
}

pub(super) fn parse_resolution(value: &str) -> (u32, u32) {
    let Some((width, height)) = value.split_once('x') else {
        return (0, 0);
    };
    (width.parse().unwrap_or(0), height.parse().unwrap_or(0))
}
