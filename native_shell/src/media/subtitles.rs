//! Merge segmented WebVTT into one sidecar, matching Python `subtitles.py`.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

const MPEGTS_CLOCK: f64 = 90_000.0;
const MPEGTS_MODULO: u64 = 1u64 << 33;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebVttSegment {
    pub text: String,
    pub init_header: Option<Arc<str>>,
    pub discontinuity: bool,
}

#[derive(Clone, Debug)]
struct Cue {
    start: f64,
    end: f64,
    settings: String,
    payload: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TimestampMap {
    local: f64,
    mpegts: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ParsedTimestampMap {
    Absent,
    Invalid,
    Valid(TimestampMap),
}

#[derive(Clone, Copy, Default)]
struct ResolvedTimestampMap {
    ticks: Option<u128>,
    offset: f64,
}

impl ResolvedTimestampMap {
    /// Shifts cues so `MPEGTS` lands at its distance from `start`, the media's
    /// first presentation time: the remuxed output starts at zero, not at the
    /// absolute MPEG-TS clock.
    fn resolve(map: ParsedTimestampMap, anchor: Option<u128>, start: &mut Option<u128>) -> Self {
        let ParsedTimestampMap::Valid(map) = map else {
            return Self::default();
        };
        let ticks = map.mpegts.map(|raw| unwrap_mpegts(raw, anchor));
        let mpegts = match ticks {
            Some(ticks) => {
                // Without the media's own start, the first mapped subtitle segment
                // marks it.
                let origin = *start.get_or_insert(ticks);
                (ticks as f64 - origin as f64) / MPEGTS_CLOCK
            }
            None => 0.0,
        };
        Self {
            ticks,
            offset: mpegts - map.local,
        }
    }
}

fn unwrap_mpegts(raw: u64, anchor: Option<u128>) -> u128 {
    let Some(anchor) = anchor else {
        return u128::from(raw);
    };
    let modulo = u128::from(MPEGTS_MODULO);
    let ticks = anchor / modulo * modulo + u128::from(raw);
    if anchor.saturating_sub(ticks) > modulo / 2 {
        ticks + modulo
    } else if ticks >= modulo && ticks.saturating_sub(anchor) > modulo / 2 {
        ticks - modulo
    } else {
        ticks
    }
}

/// Merges standalone WebVTT documents that carry no media clock reference.
pub fn merge_webvtt_segments(texts: &[String]) -> String {
    let entries: Vec<WebVttSegment> = texts
        .iter()
        .map(|text| WebVttSegment {
            text: text.clone(),
            init_header: None,
            discontinuity: false,
        })
        .collect();
    merge_webvtt_entries(&entries, None)
}

/// Merges segmented WebVTT into one document on the output's timeline.
/// `media_start` is the first media segment's presentation time in 33-bit
/// 90 kHz ticks (see `start_time::media_start_ticks`).
pub fn merge_webvtt_entries(segments: &[WebVttSegment], media_start: Option<u64>) -> String {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    let mut start = media_start.map(u128::from);
    // The media start anchors the first unwrap; a discontinuity starts a new clock.
    let mut anchor = start;
    let mut active_init: Option<(&Arc<str>, Option<ResolvedTimestampMap>)> = None;

    for segment in segments {
        if segment.discontinuity {
            anchor = None;
            active_init = None;
        }
        if let Some(header) = &segment.init_header {
            if active_init.is_none_or(|(active, _)| !Arc::ptr_eq(active, header)) {
                active_init = Some((header, None));
            }
        } else {
            active_init = None;
        }
        let map = match parse_timestamp_map(&segment.text) {
            ParsedTimestampMap::Absent => active_init.as_mut().map_or_else(
                ResolvedTimestampMap::default,
                |(header, resolved)| {
                    *resolved.get_or_insert_with(|| {
                        ResolvedTimestampMap::resolve(
                            parse_timestamp_map(header),
                            anchor,
                            &mut start,
                        )
                    })
                },
            ),
            inline => ResolvedTimestampMap::resolve(inline, anchor, &mut start),
        };
        anchor = map.ticks.or(anchor);
        for cue in parse_cues(&segment.text) {
            let start = (cue.start + map.offset).max(0.0);
            let end = (cue.end + map.offset).max(start);
            let key = (
                (start * 1000.0).round() as i64,
                (end * 1000.0).round() as i64,
                cue.payload.clone(),
            );
            if !seen.insert(key) {
                continue;
            }
            merged.push(Cue {
                start,
                end,
                settings: cue.settings,
                payload: cue.payload,
            });
        }
    }
    merged.sort_by(|left, right| {
        left.start
            .partial_cmp(&right.start)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                left.end
                    .partial_cmp(&right.end)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    let mut lines = vec!["WEBVTT".to_string(), String::new()];
    for cue in merged {
        let mut timing = format!(
            "{} --> {}",
            format_timestamp(cue.start, '.'),
            format_timestamp(cue.end, '.')
        );
        if !cue.settings.is_empty() {
            timing.push(' ');
            timing.push_str(&cue.settings);
        }
        lines.push(timing);
        lines.push(cue.payload);
        lines.push(String::new());
    }
    lines.join("\n")
}

/// A label made safe for a file name: ASCII letters, digits, `-` and `_`;
/// anything else becomes `_`, and leading/trailing separators are dropped.
pub(crate) fn sanitize_label(raw: &str, fallback: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches(|ch| ch == '_' || ch == '.' || ch == '-');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// The sidecar label for one subtitle track: the first candidate (language,
/// then name, then id) that survives [`sanitize_label`], else `und`, made
/// unique among `used` (case-insensitively) with a `-2`, `-3`… suffix.
pub(crate) fn unique_subtitle_label(candidates: &[&str], used: &mut BTreeSet<String>) -> String {
    let base = candidates
        .iter()
        .map(|raw| sanitize_label(raw, ""))
        .find(|label| !label.is_empty())
        .unwrap_or_else(|| "und".to_string());
    let mut label = base.clone();
    let mut suffix = 2;
    while !used.insert(label.to_ascii_lowercase()) {
        label = format!("{base}-{suffix}");
        suffix += 1;
    }
    label
}

pub fn webvtt_to_srt(vtt_text: &str) -> String {
    let mut lines = Vec::new();
    for (number, cue) in parse_cues(vtt_text).into_iter().enumerate() {
        lines.push((number + 1).to_string());
        lines.push(format!(
            "{} --> {}",
            format_timestamp(cue.start, ','),
            format_timestamp(cue.end, ',')
        ));
        lines.push(strip_vtt_only_tags(&cue.payload));
        lines.push(String::new());
    }
    lines.join("\n")
}

pub fn has_cues(vtt_text: &str) -> bool {
    !parse_cues(vtt_text).is_empty()
}

fn parse_timestamp_map(text: &str) -> ParsedTimestampMap {
    let mut body = None;
    let mut saw_first_line = false;
    for raw_line in text.lines() {
        let line = raw_line
            .trim_end_matches('\r')
            .trim_start_matches('\u{feff}');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if saw_first_line {
                break;
            }
            continue;
        }
        let upper = line.to_ascii_uppercase();
        if !saw_first_line {
            saw_first_line = true;
            let trimmed_upper = trimmed.to_ascii_uppercase();
            if let Some(start) = upper.find("X-TIMESTAMP-MAP=") {
                if trimmed_upper.starts_with("X-TIMESTAMP-MAP=") {
                    body = Some(&line[start + 16..]);
                    break;
                }
            }
            if !(trimmed_upper == "WEBVTT"
                || trimmed_upper.starts_with("WEBVTT ")
                || trimmed_upper.starts_with("WEBVTT\t"))
            {
                return ParsedTimestampMap::Absent;
            }
            continue;
        }
        if is_timing_line(line) {
            return ParsedTimestampMap::Absent;
        }
        if let Some(start) = upper.find("X-TIMESTAMP-MAP=") {
            body = Some(&line[start + 16..]);
            break;
        }
    }
    let Some(body) = body else {
        return ParsedTimestampMap::Absent;
    };
    let mut local = 0.0;
    let mut mpegts = None;
    for part in body.split(',') {
        let (key, rest) = part.split_once(':').unwrap_or((part, ""));
        match key.trim().to_ascii_uppercase().as_str() {
            "LOCAL" => {
                if let Some(parsed) = parse_timestamp(rest) {
                    local = parsed;
                }
            }
            "MPEGTS" => {
                let Some(ticks) = rest
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|ticks| *ticks < MPEGTS_MODULO)
                else {
                    return ParsedTimestampMap::Invalid;
                };
                mpegts = Some(ticks);
            }
            _ => {}
        }
    }
    ParsedTimestampMap::Valid(TimestampMap { local, mpegts })
}

fn parse_cues(text: &str) -> Vec<Cue> {
    let cleaned = text.replace('\u{feff}', "").replace("\r\n", "\n");
    let mut cues = Vec::new();
    for block in cleaned.split("\n\n") {
        let lines: Vec<&str> = block
            .split('\n')
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| !line.trim().is_empty())
            .collect();
        if lines.is_empty() || is_metadata_block(&lines) {
            continue;
        }
        let Some(timing_at) = lines.iter().position(|line| is_timing_line(line)) else {
            continue;
        };
        let timing_line = lines[timing_at];
        let Some((start_raw, rest)) = timing_line.split_once("-->") else {
            continue;
        };
        let mut end_parts = rest.trim().splitn(2, char::is_whitespace);
        let end_raw = end_parts.next().unwrap_or("");
        let settings = end_parts.next().unwrap_or("").trim().to_string();
        let Some(start) = parse_timestamp(start_raw) else {
            continue;
        };
        let Some(end) = parse_timestamp(end_raw) else {
            continue;
        };
        let payload = lines[timing_at + 1..].join("\n").trim().to_string();
        if payload.is_empty() {
            continue;
        }
        cues.push(Cue {
            start,
            end,
            settings,
            payload,
        });
    }
    cues
}

fn is_metadata_block(lines: &[&str]) -> bool {
    let Some(first) = lines.first() else {
        return false;
    };
    let upper = first.trim().to_ascii_uppercase();
    upper == "WEBVTT"
        || upper.starts_with("WEBVTT ")
        || upper == "STYLE"
        || upper == "REGION"
        || upper == "NOTE"
        || upper.starts_with("NOTE ")
        || upper.starts_with("NOTE\t")
}

fn is_timing_line(line: &str) -> bool {
    line.contains("-->") && parse_timestamp(line.split("-->").next().unwrap_or("")).is_some()
}

fn parse_timestamp(value: &str) -> Option<f64> {
    let text = value.trim();
    let (hms, millis) = text.split_once('.')?;
    if millis.is_empty() || !millis.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let fraction: f64 = format!("0.{millis}").parse().ok()?;
    let parts: Vec<&str> = hms.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (
            0,
            minutes.parse::<u32>().ok()?,
            seconds.parse::<u32>().ok()?,
        ),
        [hours, minutes, seconds] => (
            hours.parse::<u32>().ok()?,
            minutes.parse::<u32>().ok()?,
            seconds.parse::<u32>().ok()?,
        ),
        _ => return None,
    };
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    Some(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds as f64 + fraction)
}

fn format_timestamp(value: f64, decimal: char) -> String {
    let total_ms = (value * 1000.0).round().max(0.0) as u64;
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms % 3_600_000) / 60_000;
    let seconds = (total_ms % 60_000) / 1000;
    let millis = total_ms % 1000;
    format!("{hours:02}:{minutes:02}:{seconds:02}{decimal}{millis:03}")
}

fn strip_vtt_only_tags(payload: &str) -> String {
    let mut out = String::with_capacity(payload.len());
    let bytes = payload.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            if let Some(end) = payload[index..].find('>') {
                let tag = &payload[index + 1..index + end];
                let name = tag
                    .trim_start_matches('/')
                    .split(['.', ' ', '\t'])
                    .next()
                    .unwrap_or("");
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "v" | "c" | "lang" | "ruby" | "rt"
                ) {
                    index += end + 1;
                    continue;
                }
            }
        }
        let Some(ch) = payload[index..].chars().next() else {
            break;
        };
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn invalid_timestamp_maps_do_not_shift_valid_cues() {
        for ticks in ["inf", "NaN", "8589934592"] {
            let text = format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:01.000,MPEGTS:{ticks}\n\n00:00:02.000 --> 00:00:03.000\ncue");
            assert!(super::merge_webvtt_segments(&[text]).contains("00:00:02.000 --> 00:00:03.000"));
        }
    }

    use super::*;

    /// Merges on the absolute MPEG-TS clock (media start at tick 0).
    fn merge_absolute(texts: &[String]) -> String {
        let entries: Vec<WebVttSegment> = texts
            .iter()
            .map(|text| WebVttSegment {
                text: text.clone(),
                ..WebVttSegment::default()
            })
            .collect();
        merge_webvtt_entries(&entries, Some(0))
    }

    fn timestamp_offset(text: &str) -> f64 {
        match parse_timestamp_map(text) {
            ParsedTimestampMap::Valid(map) => {
                map.mpegts.unwrap_or(0) as f64 / MPEGTS_CLOCK - map.local
            }
            ParsedTimestampMap::Absent | ParsedTimestampMap::Invalid => 0.0,
        }
    }

    #[test]
    fn merge_applies_timestamp_map_offset_and_dedupes_boundary_cues() {
        let first = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:900000\n\n00:00.000 --> 00:02.000\n第一句\n\n00:02.000 --> 00:04.000\n第二句\n";
        let second = "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:900000\n\n00:02.000 --> 00:04.000\n第二句\n\n00:04.000 --> 00:06.000\n第三句\n";
        let merged = merge_webvtt_segments(&[first.into(), second.into()]);
        assert!(merged.starts_with("WEBVTT"));
        // Without the media start, the first mapping is the output's zero.
        assert!(merged.contains("00:00:00.000 --> 00:00:02.000"));
        assert!(merged.contains("00:00:04.000 --> 00:00:06.000"));
        assert_eq!(merged.matches("第二句").count(), 1);
        assert!(has_cues(&merged));
    }

    #[test]
    fn merge_aligns_mpegts_to_the_first_media_presentation_time() {
        let segment = |text: &str| WebVttSegment {
            text: text.into(),
            init_header: None,
            discontinuity: false,
        };
        // Video starts at 9 s on the MPEG-TS clock; the cue mapped to 10 s sits at 1 s.
        let merged = merge_webvtt_entries(
            &[segment("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:900000\n\n00:00.000 --> 00:01.000\none\n")],
            Some(810_000),
        );
        assert!(merged.contains("00:00:01.000 --> 00:00:02.000"), "{merged}");
        // LOCAL is subtracted, and a clock that wrapped after the media start stays ahead of it.
        let merged = merge_webvtt_entries(
            &[segment("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:05.000,MPEGTS:90000\n\n00:05.000 --> 00:06.000\ntwo\n")],
            Some((1u64 << 33) - 90_000),
        );
        assert!(merged.contains("00:00:02.000 --> 00:00:03.000"), "{merged}");
    }

    #[test]
    fn subtitle_labels_are_sanitized_and_deduplicated_with_a_dash_suffix() {
        assert_eq!(sanitize_label("../Startup/pwn", "und"), "Startup_pwn");
        assert_eq!(sanitize_label("..\\..\\Windows", "und"), "Windows");
        assert_eq!(sanitize_label("en-US", "und"), "en-US");
        assert_eq!(sanitize_label("...", "und"), "und");
        let mut used = BTreeSet::new();
        assert_eq!(unique_subtitle_label(&["en", "English"], &mut used), "en");
        assert_eq!(unique_subtitle_label(&["EN"], &mut used), "EN-2");
        assert_eq!(
            unique_subtitle_label(&["", "...", "sub1"], &mut used),
            "sub1"
        );
        assert_eq!(unique_subtitle_label(&["", "中文"], &mut used), "und");
        assert_eq!(unique_subtitle_label(&[], &mut used), "und-2");
    }

    #[test]
    fn merge_without_timestamp_map_keeps_original_times() {
        let merged = merge_absolute(&["WEBVTT\n\n00:00:01.500 --> 00:00:03.000\nhello\n".into()]);
        assert!(merged.contains("00:00:01.500 --> 00:00:03.000"));
    }

    #[test]
    fn cue_payload_preserves_metadata_like_prefixes() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nNOTE visible text\nSTYLE guide\nREGION name\nX-TIMESTAMP-MAP=literal payload\n";
        let cues = parse_cues(vtt);
        assert_eq!(cues.len(), 1);
        assert_eq!(
            cues[0].payload,
            "NOTE visible text\nSTYLE guide\nREGION name\nX-TIMESTAMP-MAP=literal payload"
        );
    }

    #[test]
    fn metadata_blocks_with_timing_like_text_are_not_cues() {
        let vtt = "WEBVTT\n\nNOTE parser diagnostics\n00:00:01.000 --> 00:00:02.000\nnot a cue\n\n00:00:03.000 --> 00:00:04.000\nreal cue\n";
        let cues = parse_cues(vtt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].payload, "real cue");
    }

    #[test]
    fn cue_payload_timestamp_map_does_not_shift_segment() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:900000\n";
        assert_eq!(timestamp_offset(vtt), 0.0);
        let merged = merge_absolute(&[vtt.into()]);
        assert!(merged.contains("00:00:01.000 --> 00:00:02.000"));
        assert!(!merged.contains("00:00:11.000 --> 00:00:12.000"));
    }

    #[test]
    fn webvtt_to_srt_strips_vtt_only_tags_and_uses_comma_decimals() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:02.500 align:center\n<v Speaker><i>你好</i></v>\n\n00:00:03.000 --> 00:00:04.000\n<c.yellow>world</c>\n";
        let srt = webvtt_to_srt(vtt);
        assert!(srt.contains("1\n00:00:01,000 --> 00:00:02,500\n<i>你好</i>"));
        assert!(srt.contains("2\n00:00:03,000 --> 00:00:04,000\nworld"));
        assert!(!srt.contains("<v"));
        assert!(!srt.contains("<c"));
        // Unclosed `<` followed by multibyte UTF-8 text is preserved without panicking.
        let unclosed = "WEBVTT\n\n00:00:05.000 --> 00:00:06.000\na < b 字幕😀\n";
        assert!(webvtt_to_srt(unclosed).contains("a < b 字幕😀"));
    }

    #[test]
    fn merge_entries_applies_init_header_timestamp_map_and_handles_map_switches() {
        let init_a =
            Arc::<str>::from("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:900000\n\n");
        let init_b =
            Arc::<str>::from("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:2700000\n\n");
        let segments = vec![
            WebVttSegment {
                text: "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nfrom map A\n".into(),
                init_header: Some(init_a.clone()),
                discontinuity: false,
            },
            WebVttSegment {
                // Cue-only segment with no WEBVTT header inherits init_header.
                text: "00:00:04.000 --> 00:00:06.000\ncue only map A\n".into(),
                init_header: Some(init_a.clone()),
                discontinuity: false,
            },
            WebVttSegment {
                // Segment-level X-TIMESTAMP-MAP overrides init_header.
                text: "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:1800000\n\n00:00:01.000 --> 00:00:02.000\nsegment override\n".into(),
                init_header: Some(init_a),
                discontinuity: false,
            },
            WebVttSegment {
                // Switched EXT-X-MAP applies new offset (+30s).
                text: "WEBVTT\n\n00:00:02.000 --> 00:00:04.000\nfrom map B\n".into(),
                init_header: Some(init_b),
                discontinuity: false,
            },
        ];
        assert!(Arc::ptr_eq(
            segments[0].init_header.as_ref().unwrap(),
            segments[1].init_header.as_ref().unwrap(),
        ));
        let merged = merge_webvtt_entries(&segments, Some(0));
        assert!(
            merged.contains("00:00:11.000 --> 00:00:13.000\nfrom map A"),
            "{merged}"
        );
        assert!(
            merged.contains("00:00:14.000 --> 00:00:16.000\ncue only map A"),
            "{merged}"
        );
        assert!(
            merged.contains("00:00:21.000 --> 00:00:22.000\nsegment override"),
            "{merged}"
        );
        assert!(
            merged.contains("00:00:32.000 --> 00:00:34.000\nfrom map B"),
            "{merged}"
        );
    }

    #[test]
    fn init_map_fallback_preserves_the_unwrapped_clock() {
        let before_wrap = MPEGTS_MODULO - 90_000;
        let header =
            Arc::<str>::from("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n");
        let merged = merge_webvtt_entries(&[
            WebVttSegment {
                text: "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:5000000000\n\n".into(),
                init_header: Some(Arc::clone(&header)),
                discontinuity: false,
            },
            WebVttSegment {
                text: format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{before_wrap}\n\n"),
                init_header: Some(Arc::clone(&header)),
                discontinuity: false,
            },
            WebVttSegment {
                text: "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:10890000\n\n".into(),
                init_header: Some(Arc::clone(&header)),
                discontinuity: false,
            },
            WebVttSegment {
                text: "WEBVTT\n\n00:02:01.000 --> 00:02:02.000\ninit fallback\n".into(),
                init_header: Some(header),
                discontinuity: false,
            },
            WebVttSegment {
                text: "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:11070000\n\n00:00:00.000 --> 00:00:01.000\nnext map\n".into(),
                ..WebVttSegment::default()
            },
        ], Some(0));
        assert!(
            merged.contains("26:32:45.718 --> 26:32:46.718\ninit fallback"),
            "{merged}"
        );
        assert!(
            merged.contains("26:32:46.718 --> 26:32:47.718\nnext map"),
            "{merged}"
        );
    }

    #[test]
    fn init_map_fallback_advances_the_clock_before_rollover() {
        let header =
            Arc::<str>::from("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:7000000000\n\n");
        let merged = merge_webvtt_entries(&[
            WebVttSegment {
                text: "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:4000000000\n\n".into(),
                init_header: Some(Arc::clone(&header)),
                discontinuity: false,
            },
            WebVttSegment {
                text: "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\ninit fallback\n".into(),
                init_header: Some(header),
                discontinuity: false,
            },
            WebVttSegment {
                text: "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:90000\n\n00:00:00.000 --> 00:00:01.000\nafter rollover\n".into(),
                ..WebVttSegment::default()
            },
        ], Some(0));
        assert!(
            merged.contains("26:30:44.718 --> 26:30:45.718\nafter rollover"),
            "{merged}"
        );
    }

    #[test]
    fn merge_unwraps_mpegts_across_a_long_gap() {
        for before_wrap in [MPEGTS_MODULO - 5 * 90_000, 3 * MPEGTS_MODULO / 4 - 90_000] {
            let after_wrap = 125 * 90_000;
            let merged = merge_absolute(&[
                format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{before_wrap}\n\n00:00:00.000 --> 00:00:01.000\nbefore the gap\n"),
                format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{after_wrap}\n\n00:00:00.000 --> 00:00:01.000\nafter the gap\n"),
            ]);
            assert!(
                merged.contains("26:32:48.718 --> 26:32:49.718\nafter the gap"),
                "{merged}"
            );
        }
    }

    #[test]
    fn earlier_maps_do_not_trigger_a_false_rollover_against_a_stale_anchor() {
        let segment = |ticks: u64, cue| {
            format!(
                "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{ticks}\n\n00:00:00.000 --> 00:00:01.000\n{cue}\n"
            )
        };
        let merged = merge_absolute(&[
            segment(7_000_000_000, "first reference"),
            segment(4_000_000_000, "earlier reference"),
            segment(1_000_000_000, "oldest reference"),
        ]);
        assert!(
            merged.contains("03:05:11.111 --> 03:05:12.111\noldest reference"),
            "{merged}"
        );
    }

    #[test]
    fn merge_does_not_unwrap_a_tagged_backwards_jump_far_from_the_boundary() {
        let segment = |ticks, cue, discontinuity| {
            WebVttSegment {
            text: format!(
                "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{ticks}\n\n00:00:00.000 --> 00:00:01.000\n{cue}\n"
            ),
            init_header: None,
            discontinuity,
        }
        };
        let merged = merge_webvtt_entries(
            &[
                segment(MPEGTS_MODULO - 90_000, "before wrap", false),
                segment(90_000, "after wrap", false),
                segment(6_000_000_000, "before reset", false),
                segment(180_000, "after reset", true),
            ],
            Some(0),
        );
        assert!(
            merged.contains("26:30:44.718 --> 26:30:45.718\nafter wrap"),
            "{merged}"
        );
        assert!(
            merged.contains("00:00:02.000 --> 00:00:03.000\nafter reset"),
            "{merged}"
        );
    }

    #[test]
    fn merge_unwraps_33bit_mpegts_rollover_but_resets_on_discontinuity() {
        let before_wrap = MPEGTS_MODULO - 90_000; // 2^33 - 1s (~95442.718s = 26:30:42.718)
        let after_wrap = 90_000; // +1s past wraparound -> unwrapped = 2^33 + 1s (~95444.718s = 26:30:44.718)
        let later_after_wrap = 270_000; // +3s past wraparound -> unwrapped = 2^33 + 3s (~95446.718s)

        let seg0 = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{before_wrap}\n\n00:00:00.000 --> 00:00:01.000\nbefore wrap\n"
        );
        let seg1 = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{after_wrap}\n\n00:00:00.000 --> 00:00:01.000\nafter wrap\n"
        );
        let seg2 = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{later_after_wrap}\n\n00:00:00.000 --> 00:00:01.000\nlater after wrap\n"
        );

        // Continuous timeline (no discontinuity): unwraps across 2^33 without jumping back ~26.5h.
        let unwrapped = merge_absolute(&[seg0.clone(), seg1.clone(), seg2.clone()]);
        let pos_before = unwrapped.find("before wrap").unwrap();
        let pos_after = unwrapped.find("after wrap").unwrap();
        let pos_later = unwrapped.find("later after wrap").unwrap();
        assert!(
            pos_before < pos_after && pos_after < pos_later,
            "cues must stay monotonic across 33-bit wraparound:\n{unwrapped}"
        );
        assert!(
            unwrapped.contains("26:30:42.718 --> 26:30:43.718\nbefore wrap"),
            "{unwrapped}"
        );
        assert!(
            unwrapped.contains("26:30:44.718 --> 26:30:45.718\nafter wrap"),
            "{unwrapped}"
        );
        assert!(
            unwrapped.contains("26:30:46.718 --> 26:30:47.718\nlater after wrap"),
            "{unwrapped}"
        );

        // Contrast with EXT-X-DISCONTINUITY: clock reset must NOT be unwrapped by +2^33.
        let reset = merge_webvtt_entries(
            &[
                WebVttSegment {
                    text: seg0,
                    init_header: None,
                    discontinuity: false,
                },
                WebVttSegment {
                    text: seg1,
                    init_header: None,
                    discontinuity: true,
                },
                WebVttSegment {
                    text: seg2,
                    init_header: None,
                    discontinuity: false,
                },
            ],
            Some(0),
        );
        assert!(
            reset.contains("00:00:01.000 --> 00:00:02.000\nafter wrap"),
            "discontinuity must reset 33-bit unwrap state:\n{reset}"
        );
        assert!(
            reset.contains("00:00:03.000 --> 00:00:04.000\nlater after wrap"),
            "post-discontinuity segments must stay in reset epoch:\n{reset}"
        );
        assert!(
            reset.contains("26:30:42.718 --> 26:30:43.718\nbefore wrap"),
            "{reset}"
        );
    }
}
