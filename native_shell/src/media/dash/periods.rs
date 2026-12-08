//! Periods.

use super::*;

/// Picks the representation in `period` that continues `chosen`: same kind,
/// then same contentType / mimeType / lang, then the closest bandwidth/height.
pub(super) fn match_period_track<'a>(
    representations: &'a [Representation],
    period: usize,
    chosen: &Representation,
    preferred_variant_id: &str,
) -> Option<&'a Representation> {
    if is_video(chosen) {
        let videos = representations
            .iter()
            .filter(|r| r.period == period && is_video(r));
        if let Some(rep) = exact_video(videos, preferred_variant_id) {
            return Some(rep);
        }
    }
    let kind = track_kind(chosen);
    let chosen_codec = codec_family(&chosen.codecs);
    representations
        .iter()
        .filter(|item| item.period == period && track_kind(item) == kind)
        .filter(|item| {
            kind != 2 || chosen.lang.is_empty() || item.lang.eq_ignore_ascii_case(&chosen.lang)
        })
        .min_by_key(|item| {
            let codec = codec_family(&item.codecs);
            (
                !chosen_codec.is_empty() && !codec.is_empty() && codec != chosen_codec,
                !item.content_type.eq_ignore_ascii_case(&chosen.content_type),
                !item.lang.eq_ignore_ascii_case(&chosen.lang),
                !item.mime.eq_ignore_ascii_case(&chosen.mime),
                item.bandwidth.abs_diff(chosen.bandwidth),
                item.height.abs_diff(chosen.height),
                item.id != chosen.id,
            )
        })
}

/// Resolves `chosen` (from Period 0) in every Period of a static manifest and
/// returns the per-Period parts in document order.
pub(super) fn period_parts(
    manifest: &DashManifest,
    chosen: &Representation,
    preferred_variant_id: &str,
) -> Result<Vec<Representation>, String> {
    let mut parts = vec![chosen.clone()];
    for period in 1..manifest.period_count {
        let part = match_period_track(
            &manifest.representations,
            period,
            chosen,
            preferred_variant_id,
        )
        .ok_or_else(|| {
            format!(
                "多 Period DASH 第 {} 个 Period 缺少与所选轨道（{}）匹配的轨道",
                period + 1,
                chosen.id
            )
        })?;
        parts.push(part.clone());
    }
    Ok(parts)
}

pub(super) fn codec_family(codecs: &str) -> String {
    codecs
        .split(['.', ','])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Appends later Periods' segments to the first Period's track. A Period whose
/// initialization differs keeps its init as an in-line segment (listed in
/// `init_markers`), which the local playlist turns into a discontinuity with a
/// new EXT-X-MAP so FFmpeg merges it without re-encoding.
pub(super) fn concat_period_parts(parts: Vec<Representation>) -> Result<Representation, String> {
    let mut parts = parts.into_iter();
    let mut out = parts.next().ok_or("DASH Period 为空")?;
    let first_codec = codec_family(&out.codecs);
    let mut aligned = out.media_durations.len() == out.media.len();
    let mut current_init = (out.init.clone(), out.init_range);
    for (offset, part) in parts.enumerate() {
        let number = offset + 2;
        if out.whole_file || part.whole_file {
            return Err(
                "多 Period DASH 中无 indexRange 的 SegmentBase 整文件轨道暂不支持拼接".into(),
            );
        }
        let codec = codec_family(&part.codecs);
        if !first_codec.is_empty() && !codec.is_empty() && codec != first_codec {
            return Err(format!(
                "多 Period DASH 第 {number} 个 Period 的编码（{}）与第 1 个 Period（{}）不同，无法无损拼接",
                part.codecs, out.codecs
            ));
        }
        if part.media.is_empty() {
            return Err(format!(
                "多 Period DASH 第 {number} 个 Period 没有可下载的分片"
            ));
        }
        let init = (part.init.clone(), part.init_range);
        if init != current_init {
            let Some(url) = part.init.clone() else {
                return Err(format!(
                    "多 Period DASH 第 {number} 个 Period 缺少初始化段，无法与前一个 Period 拼接"
                ));
            };
            out.init_markers.push(out.media.len());
            out.media.push(url);
            out.media_ranges.push(part.init_range);
            out.media_durations.push(0.0);
            current_init = init;
        } else {
            // tfdt may restart even when the initialization URL is unchanged.
            out.period_markers.push(out.media.len());
        }
        aligned &= part.media_durations.len() == part.media.len();
        out.media.extend(part.media);
        out.media_ranges.extend(part.media_ranges);
        out.media_durations.extend(part.media_durations);
    }
    if !aligned {
        // 缺少准确时间轴时不伪造预览时长，与单 Period 行为一致。
        out.media_durations.clear();
    }
    Ok(out)
}

pub(super) fn expand_periods(
    manifest: &DashManifest,
    chosen: Representation,
    preferred_variant_id: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
) -> Result<Representation, String> {
    if manifest.period_count <= 1 || manifest.dynamic {
        let mut track = chosen;
        expand_segment_base(&mut track, headers, proxy, control)?;
        return Ok(track);
    }
    let mut parts = period_parts(manifest, &chosen, preferred_variant_id)?;
    for part in &mut parts {
        expand_segment_base(part, headers, proxy, control)?;
    }
    concat_period_parts(parts)
}

pub(super) fn segment_file_name(
    index: usize,
    track: &Representation,
    marker_index: usize,
) -> String {
    if track.init_markers.contains(&marker_index) {
        format!("seg-{index:04}-init.mp4")
    } else if track.period_markers.contains(&marker_index) {
        format!("seg-{index:04}-period.m4s")
    } else {
        format!("seg-{index:04}.m4s")
    }
}
