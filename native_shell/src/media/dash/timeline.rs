//! Timeline.

use super::*;

/// Period@start / @duration per ISO 23009-1 5.3.2: a missing start follows the
/// previous Period's end; a missing duration runs to the next Period's start or
/// to mediaPresentationDuration for the last Period.
pub(super) fn period_durations(
    periods: &[roxmltree::Node<'_, '_>],
    root: roxmltree::Node<'_, '_>,
) -> Vec<Option<f64>> {
    let explicit_start = |period: roxmltree::Node<'_, '_>| {
        period.attribute("start").and_then(parse_duration_seconds)
    };
    let mut out = Vec::with_capacity(periods.len());
    let mut previous_end = Some(0.0);
    for (index, period) in periods.iter().enumerate() {
        let start = explicit_start(*period).or(if index == 0 { Some(0.0) } else { previous_end });
        let duration = period
            .attribute("duration")
            .and_then(parse_duration_seconds)
            .or_else(|| {
                let end = match periods.get(index + 1) {
                    Some(next) => explicit_start(*next)?,
                    None => root
                        .attribute("mediaPresentationDuration")
                        .and_then(parse_duration_seconds)?,
                };
                Some(end - start?)
            })
            .filter(|duration| duration.is_finite() && *duration > 0.0);
        previous_end = start
            .zip(duration)
            .map(|(start, duration)| start + duration);
        out.push(duration);
    }
    out
}

// 十进制时长转 f64 后可能略高于整数刻度，不能因此多请求一个分片。
pub(super) fn ceil_segment_units(value: f64) -> f64 {
    let nearest = value.round();
    if (value - nearest).abs() <= value.abs() * f64::EPSILON * 4.0 {
        nearest
    } else {
        value.ceil()
    }
}

pub(super) fn consume_url_budget(url: &str, remaining: &mut usize) -> Result<(), String> {
    if url.is_empty() {
        return Err("invalid DASH resource URL".into());
    }
    *remaining = remaining
        .checked_sub(url.len())
        .ok_or("DASH manifest exceeds URL byte budget")?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct LivePresentationWindow {
    pub(super) edge: f64,
    pub(super) start: f64,
    pub(super) expired_before: Option<f64>,
    pub(super) continuing: bool,
}

pub(super) fn parse_availability_start_time(
    root: roxmltree::Node<'_, '_>,
) -> Result<Option<(f64, Option<f64>)>, String> {
    let Some(stamp) = root.attribute("availabilityStartTime") else {
        return Ok(None);
    };
    let bytes = stamp.as_bytes();
    if bytes.len() < 20
        || !bytes[..19]
            .iter()
            .enumerate()
            .all(|(index, byte)| match index {
                4 | 7 => *byte == b'-',
                10 => *byte == b'T',
                13 | 16 => *byte == b':',
                _ => byte.is_ascii_digit(),
            })
    {
        return Err("invalid DASH availabilityStartTime".into());
    }
    let zone = stamp[19..].trim_start_matches(|ch: char| ch == '.' || ch.is_ascii_digit());
    if zone != "Z"
        && !(zone.len() == 6
            && matches!(zone.as_bytes()[0], b'+' | b'-')
            && zone.as_bytes()[3] == b':'
            && zone.as_bytes()[1..3]
                .iter()
                .chain(&zone.as_bytes()[4..])
                .all(u8::is_ascii_digit))
    {
        return Err("invalid DASH availabilityStartTime timezone".into());
    }
    let epoch = crate::net_policy::parse_rfc3339_epoch(stamp)
        .ok_or("invalid DASH availabilityStartTime")? as f64;
    let fraction = stamp
        .split_once('.')
        .map(|(_, tail)| {
            let digits = tail.split(['Z', '+', '-']).next().unwrap_or("");
            if digits.is_empty() || !digits.bytes().all(|ch| ch.is_ascii_digit()) {
                return Err("invalid DASH availabilityStartTime fraction");
            }
            format!("0.{digits}")
                .parse::<f64>()
                .map_err(|_| "invalid DASH availabilityStartTime fraction")
        })
        .transpose()?
        .unwrap_or(0.0);
    let declared_depth = root
        .attribute("timeShiftBufferDepth")
        .map(|value| {
            parse_duration_seconds(value)
                .filter(|value| *value > 0.0)
                .ok_or("invalid DASH timeShiftBufferDepth")
        })
        .transpose()?;
    Ok(Some((epoch + fraction, declared_depth)))
}

pub(super) fn live_presentation_window(
    root: roxmltree::Node<'_, '_>,
    now: f64,
    recorded_until: Option<f64>,
) -> Result<LivePresentationWindow, String> {
    let (ast, declared_depth) = parse_availability_start_time(root)?
        .ok_or("dynamic DASH duration template requires availabilityStartTime")?;
    let depth = declared_depth.unwrap_or(60.0);
    let edge = now - ast;
    if !edge.is_finite() {
        return Err("invalid dynamic DASH clock".into());
    }
    Ok(LivePresentationWindow {
        edge,
        start: recorded_until.map_or(edge - depth, |cursor| {
            if declared_depth.is_some() {
                cursor.max(edge - depth)
            } else {
                cursor
            }
        }),
        expired_before: declared_depth.map(|depth| edge - depth),
        continuing: recorded_until.is_some(),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn expand_live_duration(
    window: LivePresentationWindow,
    templates: &[roxmltree::Node<'_, '_>],
    template: &str,
    base_url: &str,
    id: &str,
    bandwidth: u64,
    period_start: f64,
    period_duration: Option<f64>,
    durations: &mut Vec<f64>,
    presentation_starts: &mut Vec<f64>,
    segment_budget: &mut u64,
    url_budget: &mut usize,
) -> Result<(Vec<String>, Option<f64>), String> {
    const MAX_LIVE_SEGMENTS: u64 = 1200;
    let attr = |key: &str| templates.iter().find_map(|node| node.attribute(key));
    let integer = |key: &str, default: Option<u64>| -> Result<u64, String> {
        match attr(key) {
            Some(value) => value
                .parse()
                .map_err(|_| format!("invalid dynamic DASH {key}")),
            None => default.ok_or_else(|| format!("dynamic DASH requires SegmentTemplate {key}")),
        }
    };
    let duration = integer("duration", None)?;
    let timescale = integer("timescale", Some(1))?;
    let offset = integer("presentationTimeOffset", Some(0))?;
    let start_number = integer("startNumber", Some(1))?;
    if duration == 0 || timescale == 0 {
        return Err("dynamic DASH duration and timescale must be positive".into());
    }
    let elapsed = window.edge - period_start;
    if !elapsed.is_finite() || !period_start.is_finite() || period_start < 0.0 {
        return Err("invalid dynamic DASH clock or Period start".into());
    }
    if period_duration.is_some_and(|duration| period_start + duration <= window.start) {
        return Ok((Vec::new(), None));
    }
    let edge = period_duration.map_or(elapsed, |duration| elapsed.min(duration));
    if edge <= 0.0 {
        return Ok((Vec::new(), None));
    }
    let units = edge * timescale as f64;
    if !units.is_finite() || units >= (1u64 << 53) as f64 {
        return Err("dynamic DASH timeline exceeds precise integer range".into());
    }
    let count = if period_duration.is_some_and(|duration| elapsed >= duration) {
        ceil_segment_units(units / duration as f64)
    } else {
        units / duration as f64
    }
    .floor() as u64;
    let first = (((window.start - period_start).max(0.0) * timescale as f64) / duration as f64)
        .floor() as u64;
    if window.continuing && count.saturating_sub(first) > MAX_LIVE_SEGMENTS {
        return Err("dynamic DASH refresh exceeds contiguous segment limit".into());
    }
    let first = first.max(count.saturating_sub(MAX_LIVE_SEGMENTS));
    *segment_budget = segment_budget
        .checked_sub(count.saturating_sub(first))
        .ok_or("dynamic DASH manifest exceeds live segment budget")?;
    let mut media = Vec::new();
    for index in first..count {
        let number = start_number
            .checked_add(index)
            .ok_or("DASH segment number overflow")?;
        let time = index
            .checked_mul(duration)
            .and_then(|time| time.checked_add(offset))
            .ok_or("DASH timeline overflow")?;
        let url = resolve(
            base_url,
            &apply_template(template, id, number, time, bandwidth)?,
        );
        consume_url_budget(&url, url_budget)?;
        media.push(url);
        let end = (index + 1) as f64 * duration as f64 / timescale as f64;
        let begin = index as f64 * duration as f64 / timescale as f64;
        let clamped_begin = begin.max(0.0);
        durations.push((end.min(edge) - clamped_begin).max(0.0));
        presentation_starts.push(period_start + clamped_begin);
    }
    let end = (!media.is_empty())
        .then_some(period_start + (count as f64 * duration as f64 / timescale as f64).min(edge));
    Ok((media, end))
}

#[derive(Clone, Copy)]
pub(super) struct TimelineLiveClip {
    pub(super) period_start: f64,
    pub(super) live_end: f64,
    pub(super) cutoff_in_period: Option<f64>,
}

pub(super) fn timeline_segment_bounds(
    clock: u64,
    offset: u64,
    duration: u64,
    timescale: u64,
) -> (f64, f64, f64) {
    let seg_start = (clock as f64 - offset as f64) / timescale as f64;
    let seg_dur = duration as f64 / timescale as f64;
    let seg_end = seg_start + seg_dur;
    (seg_start, seg_dur, seg_end)
}

pub(super) fn timeline_segment_is_before_dvr_cutoff(seg_end: f64, cutoff: f64) -> bool {
    seg_end <= cutoff + 1e-9
}

#[allow(clippy::too_many_arguments)]
pub(super) fn expand_timeline(
    templates: &[roxmltree::Node<'_, '_>],
    template: &str,
    base_url: &str,
    (id, bandwidth): (&str, u64),
    period_duration: Option<f64>,
    live_clip: Option<TimelineLiveClip>,
    durations: &mut Vec<f64>,
    presentation_starts: &mut Vec<f64>,
    url_budget: &mut usize,
) -> Result<(Vec<String>, Option<f64>), String> {
    let template_attr = |key: &str| {
        templates
            .iter()
            .find_map(|template| template.attribute(key))
    };
    let timeline = templates
        .iter()
        .find_map(|template| mpd_child(*template, "SegmentTimeline"));
    let start_number = template_attr("startNumber")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1);
    apply_template(template, id, start_number, 0, bandwidth)?;
    let mut media = Vec::new();
    let mut number = start_number;
    let mut clock = 0u64;
    // 固定时长模板没有 SegmentTimeline，按 Period 的边界展开，保留最后一个短分片。
    let Some(timeline) = timeline else {
        if let (Some(seconds), Some(duration)) = (
            period_duration,
            template_attr("duration").and_then(|value| value.parse::<u64>().ok()),
        ) {
            let timescale = template_attr("timescale")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(1);
            let count = ceil_segment_units(seconds * timescale as f64 / duration as f64);
            if duration > 0 && timescale > 0 && count.is_finite() && count <= 1_000_000.0 {
                let offset = template_attr("presentationTimeOffset")
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                for index in 0..count as u64 {
                    durations.push((duration as f64 / timescale as f64).min(
                        (seconds - index as f64 * duration as f64 / timescale as f64).max(0.0),
                    ));
                    let url = resolve(
                        base_url,
                        &apply_template(
                            template,
                            id,
                            start_number.saturating_add(index),
                            offset.saturating_add(index.saturating_mul(duration)),
                            bandwidth,
                        )?,
                    );
                    consume_url_budget(&url, url_budget)?;
                    media.push(url);
                }
            }
        }
        return Ok((media, None));
    };
    let timescale = template_attr("timescale")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1)
        .max(1);
    let offset = template_attr("presentationTimeOffset")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let mut last_emitted_end = None;
    for entry in timeline
        .children()
        .filter(|node| mpd_element(*node, "S", timeline))
    {
        let duration = entry
            .attribute("d")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|duration| *duration > 0)
            .ok_or("invalid DASH timeline duration")?;
        let time = entry
            .attribute("t")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(clock);
        let repeat = entry
            .attribute("r")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let mut entry_start_time = time;
        let mut skipped_before_cutoff = 0u64;
        let repeat = if repeat == -1 {
            let next_time = entry
                .next_siblings()
                .skip(1)
                .find(|node| mpd_element(*node, "S", timeline))
                .and_then(|next| next.attribute("t")?.parse::<u64>().ok());
            if let Some(next_time) = next_time {
                let Some(span) = next_time.checked_sub(time).filter(|span| *span > 0) else {
                    return Err("unbounded DASH negative timeline repeat".into());
                };
                span.div_ceil(duration).saturating_sub(1)
            } else if let Some(seconds) = period_duration {
                let boundary =
                    offset.saturating_add(ceil_segment_units(seconds * timescale as f64) as u64);
                let Some(span) = boundary.checked_sub(time).filter(|span| *span > 0) else {
                    return Err("unbounded DASH negative timeline repeat".into());
                };
                span.div_ceil(duration).saturating_sub(1)
            } else if let Some(clip) = live_clip {
                let live_units = (clip.live_end * timescale as f64 + 1e-6).floor();
                if !live_units.is_finite() || live_units <= 0.0 {
                    continue;
                }
                if live_units >= u64::MAX as f64 {
                    return Err("DASH timeline overflow".into());
                }
                let boundary = u128::from(offset) + u128::from(live_units as u64);
                let Some(first_end) = time.checked_add(duration) else {
                    return Err("DASH timeline overflow".into());
                };
                if boundary < u128::from(first_end) {
                    continue;
                }
                let total_segments = (boundary - u128::from(time)) / u128::from(duration);
                let mut skip: u128 = 0;
                if let Some(cutoff) = clip.cutoff_in_period {
                    let cutoff_units = (cutoff * timescale as f64).floor();
                    if cutoff_units.is_finite() && cutoff_units > -(u64::MAX as f64) {
                        let cutoff_ticks = i128::from(offset)
                            + if cutoff_units >= u64::MAX as f64 {
                                i128::from(u64::MAX)
                            } else {
                                cutoff_units as i128
                            };
                        let time_i128 = i128::from(time);
                        if cutoff_ticks > time_i128 {
                            let raw_skip =
                                ((cutoff_ticks - time_i128) as u128) / u128::from(duration);
                            // Start one segment before `raw_skip`, then refine against the
                            // authoritative `seg_end <= cutoff + 1e-9` predicate before checking
                            // the 1,000,000 kept-segment cap.
                            skip = raw_skip.min(total_segments).saturating_sub(1);
                        }
                    }
                }
                if skip > 0 {
                    let delta_clock = skip
                        .checked_mul(u128::from(duration))
                        .and_then(|delta| u64::try_from(delta).ok())
                        .ok_or("DASH timeline overflow")?;
                    entry_start_time = time
                        .checked_add(delta_clock)
                        .ok_or("DASH timeline overflow")?;
                }
                if let Some(cutoff) = clip.cutoff_in_period.filter(|cutoff| cutoff.is_finite()) {
                    for _ in 0..4 {
                        if skip >= total_segments {
                            break;
                        }
                        let (_, _, seg_end) =
                            timeline_segment_bounds(entry_start_time, offset, duration, timescale);
                        if !timeline_segment_is_before_dvr_cutoff(seg_end, cutoff) {
                            break;
                        }
                        skip += 1;
                        entry_start_time = entry_start_time
                            .checked_add(duration)
                            .ok_or("DASH timeline overflow")?;
                    }
                }
                if skip > 0 {
                    skipped_before_cutoff =
                        u64::try_from(skip).map_err(|_| "DASH segment number overflow")?;
                }
                let remaining = total_segments.saturating_sub(skip);
                if remaining == 0 {
                    if skipped_before_cutoff > 0 {
                        number = number
                            .checked_add(skipped_before_cutoff)
                            .ok_or("DASH segment number overflow")?;
                    }
                    clock = entry_start_time;
                    continue;
                }
                u64::try_from(remaining.saturating_sub(1))
                    .map_err(|_| "DASH timeline exceeds segment limit")?
            } else {
                return Err("unbounded DASH negative timeline repeat".into());
            }
        } else {
            u64::try_from(repeat).map_err(|_| "invalid DASH timeline repeat")?
        };
        if repeat >= 1_000_000
            || (media.len() as u64)
                .checked_add(repeat)
                .and_then(|count| count.checked_add(1))
                .is_none_or(|count| count > 1_000_000)
        {
            return Err("DASH timeline exceeds segment limit".into());
        }
        if skipped_before_cutoff > 0 {
            number = number
                .checked_add(skipped_before_cutoff)
                .ok_or("DASH segment number overflow")?;
        }
        clock = entry_start_time;
        let mut clipped_future = false;
        for _ in 0..=repeat {
            let (seg_start, seg_dur, seg_end) =
                timeline_segment_bounds(clock, offset, duration, timescale);
            if let Some(clip) = live_clip {
                let period_finished = period_duration.is_some_and(|pd| clip.live_end + 1e-9 >= pd);
                if period_finished {
                    if period_duration.is_some_and(|pd| seg_start >= pd - 1e-9) {
                        clipped_future = true;
                        break;
                    }
                } else if seg_end > clip.live_end + 1e-9 {
                    clipped_future = true;
                    break;
                }
                if clip
                    .cutoff_in_period
                    .is_some_and(|cutoff| timeline_segment_is_before_dvr_cutoff(seg_end, cutoff))
                {
                    number = number
                        .checked_add(1)
                        .ok_or("DASH segment number overflow")?;
                    clock = clock
                        .checked_add(duration)
                        .ok_or("DASH timeline overflow")?;
                    continue;
                }
            }
            let clamped_end = period_duration.map_or(seg_end, |pd| seg_end.min(pd));
            let emitted_dur = if live_clip.is_some() {
                (clamped_end - seg_start).max(0.0)
            } else {
                seg_dur
            };
            durations.push(emitted_dur);
            let url = resolve(
                base_url,
                &apply_template(template, id, number, clock, bandwidth)?,
            );
            consume_url_budget(&url, url_budget)?;
            media.push(url);
            if let Some(clip) = live_clip {
                presentation_starts.push(clip.period_start + seg_start);
                last_emitted_end = Some(clip.period_start + clamped_end);
            }
            number = number
                .checked_add(1)
                .ok_or("DASH segment number overflow")?;
            clock = clock
                .checked_add(duration)
                .ok_or("DASH timeline overflow")?;
        }
        if clipped_future {
            break;
        }
    }
    Ok((media, last_emitted_end))
}

pub(super) const MAX_DASH_TEMPLATE_WIDTH: usize = 32;
pub(super) const MAX_DASH_TEMPLATE_URL_BYTES: usize = 8192;

pub(super) fn apply_template(
    template: &str,
    id: &str,
    number: u64,
    time: u64,
    bandwidth: u64,
) -> Result<String, String> {
    fn append(out: &mut String, value: &str) -> Result<(), String> {
        if value.len() > MAX_DASH_TEMPLATE_URL_BYTES - out.len() {
            return Err("DASH template URL exceeds byte limit".into());
        }
        out.push_str(value);
        Ok(())
    }

    let mut out = String::new();
    let mut remaining = template;
    while let Some(start) = remaining.find('$') {
        append(&mut out, &remaining[..start])?;
        remaining = &remaining[start + 1..];
        if let Some(rest) = remaining.strip_prefix('$') {
            append(&mut out, "$")?;
            remaining = rest;
            continue;
        }
        let end = remaining
            .find('$')
            .ok_or("unterminated DASH template identifier")?;
        let token = &remaining[..end];
        remaining = &remaining[end + 1..];
        let (identifier, format) = token
            .split_once('%')
            .map_or((token, None), |(name, format)| (name, Some(format)));
        if identifier == "RepresentationID" {
            if format.is_some() {
                return Err("DASH RepresentationID cannot have a format tag".into());
            }
            append(&mut out, id)?;
            continue;
        }
        let value = match identifier {
            "Number" => number,
            "Bandwidth" => bandwidth,
            "Time" => time,
            "SubNumber" => {
                return Err("DASH SubNumber requires unsupported subsegment addressing".into())
            }
            _ => return Err("unknown DASH template identifier".into()),
        };
        let width = match format {
            None => 0,
            Some(format) => {
                let digits = format
                    .strip_prefix('0')
                    .and_then(|value| value.strip_suffix('d'))
                    .filter(|value| value.bytes().all(|ch| ch.is_ascii_digit()))
                    .ok_or("invalid DASH template format tag")?;
                let width = if digits.is_empty() {
                    0
                } else {
                    digits
                        .parse::<usize>()
                        .map_err(|_| "DASH template width exceeds limit")?
                };
                if width > MAX_DASH_TEMPLATE_WIDTH {
                    return Err("DASH template width exceeds limit".into());
                }
                width
            }
        };
        let length = value.to_string().len().max(width);
        if length > MAX_DASH_TEMPLATE_URL_BYTES - out.len() {
            return Err("DASH template URL exceeds byte limit".into());
        }
        append(&mut out, &format!("{value:0width$}"))?;
    }
    append(&mut out, remaining)?;
    Ok(out)
}
