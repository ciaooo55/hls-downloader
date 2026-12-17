//! Native DASH downloader. Compatible tracks are stitched in Period order.

use crate::http_engine::{
    entry_network_scope, fetch_manifest_bytes, media_network_scope, public_entry,
    set_media_network_scope, validate_media_target,
};
use crate::media::playlist_leaf;
use crate::media::retry::{sleep_checked, RetryPolicy, SegmentError, MAX_CONSECUTIVE_SKIPS};
use crate::media::subtitles::{
    has_cues, merge_webvtt_segments, unique_subtitle_label, webvtt_to_srt,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod manifest;
pub use manifest::parse_mpd;
pub(crate) use manifest::parse_mpd_document;
use manifest::*;
mod live;
use live::*;
mod periods;
use periods::*;
mod segments;
pub(crate) use segments::dash_file_identity;
use segments::*;
mod preview;
use preview::*;
mod subtitles;
use subtitles::*;
mod timeline;
use timeline::*;

#[derive(Debug, Clone, PartialEq)]
pub struct DashManifest {
    document_url: String,
    pub dynamic: bool,
    pub period_count: usize,
    pub representations: Vec<Representation>,
    periods: Vec<DashPeriod>,
    expired_periods: HashSet<usize>,
    before_start_window_periods: HashSet<usize>,
    /// Server clock minus local clock in seconds, from the MPD's UTCTiming.
    clock_offset: f64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct DashPeriod {
    id: Option<String>,
    start: Option<f64>,
}

impl DashPeriod {
    fn from_node(node: roxmltree::Node<'_, '_>) -> Self {
        Self {
            id: node
                .attribute("id")
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            start: node.attribute("start").and_then(parse_duration_seconds),
        }
    }

    fn same_as(&self, other: &Self) -> bool {
        match (&self.id, &other.id) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.start == other.start,
            _ => self.start.is_some() && self.start == other.start,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Representation {
    pub id: String,
    pub bandwidth: u64,
    pub height: u32,
    pub mime: String,
    pub lang: String,
    pub codecs: String,
    pub content_type: String,
    pub label: String,
    pub base_url: String,
    media_template: Option<String>,
    pub init: Option<String>,
    pub init_range: Option<ByteRange>,
    pub index_range: Option<ByteRange>,
    pub media: Vec<String>,
    pub media_ranges: Vec<Option<ByteRange>>,
    pub media_durations: Vec<f64>,
    media_presentation_starts: Vec<f64>,
    pub live_end: Option<f64>,
    /// Zero-based index of the Period this representation belongs to.
    pub period: usize,
    /// Indices in `media` that are a later Period's initialization segment
    /// (stitched multi-period tracks only).
    pub init_markers: Vec<usize>,
    /// Later Period boundaries that reuse the current initialization (or have none).
    pub period_markers: Vec<usize>,
    /// SegmentBase without indexRange: the whole BaseURL is one segment.
    pub whole_file: bool,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ByteRange {
    pub start: u64,
    pub length: u64,
}

// Bound the fetched index, using the original CSidxParser's buffer budget.
const MAX_SIDX_BYTES: u64 = 3_000_000;

pub fn representation_choices(manifest: &DashManifest) -> Vec<crate::StreamVariant> {
    let mut choices: Vec<_> = manifest
        .representations
        .iter()
        .filter(|item| item.period == 0 && is_video(item))
        .map(|item| crate::StreamVariant {
            label: if item.height > 0 {
                format!("{}p · {} kbps", item.height, item.bandwidth / 1000)
            } else {
                format!("{} kbps", item.bandwidth / 1000)
            },
            bandwidth: item.bandwidth,
            height: item.height,
            kind: "video".into(),
            name: item.id.clone(),
        })
        .collect();
    choices.sort_by_key(|item| u64::MAX - item.bandwidth);
    choices
}

pub fn audio_choices(manifest: &DashManifest) -> Vec<crate::StreamVariant> {
    let mut choices: Vec<_> = manifest
        .representations
        .iter()
        .filter(|item| item.period == 0 && is_audio(item))
        .map(|item| crate::StreamVariant {
            label: {
                let title = if item.label.is_empty() {
                    item.id.as_str()
                } else {
                    item.label.as_str()
                };
                if item.lang.is_empty() {
                    title.to_string()
                } else {
                    format!("{title} · {}", item.lang)
                }
            },
            bandwidth: item.bandwidth,
            height: 0,
            kind: "audio".into(),
            name: if item.label.is_empty() {
                item.id.clone()
            } else {
                item.label.clone()
            },
        })
        .collect();
    choices.sort_by_key(|item| item.label.clone());
    choices
}

fn exact_video<'a>(
    videos: impl Iterator<Item = &'a Representation> + Clone,
    id: &str,
) -> Option<&'a Representation> {
    if id.is_empty() {
        return None;
    }
    if let Some(rep) = videos.clone().find(|r| r.id == id) {
        return Some(rep);
    }
    if crate::http_engine::request_origin(id).is_empty() {
        return None;
    }
    let mut matches = videos.filter(|r| {
        r.base_url == id
            || r.init.as_deref() == Some(id)
            || r.media_template
                .as_ref()
                .is_some_and(|template| resolve(&r.base_url, template) == id)
            || r.media.iter().any(|url| url == id)
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn select_video<'a>(
    representations: &'a [Representation],
    preferred_bandwidth: u64,
    preferred_height: u32,
    preferred_variant_id: &str,
) -> Option<&'a Representation> {
    let videos: Vec<_> = representations
        .iter()
        .filter(|item| is_video(item))
        .collect();
    if let Some(rep) = exact_video(videos.iter().copied(), preferred_variant_id) {
        return Some(rep);
    }
    if preferred_bandwidth > 0 {
        videos.into_iter().min_by_key(|item| {
            (
                item.bandwidth.abs_diff(preferred_bandwidth),
                item.height.abs_diff(preferred_height),
            )
        })
    } else if preferred_height > 0 {
        videos.into_iter().min_by_key(|item| {
            (
                item.height.abs_diff(preferred_height),
                std::cmp::Reverse(item.bandwidth),
            )
        })
    } else {
        videos.into_iter().max_by_key(|item| item.bandwidth)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn download_dash_selected(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    task_dir: &Path,
    control: &Path,
    preferred_bandwidth: u64,
    preferred_height: u32,
    preferred_variant_id: &str,
    download_subtitles: bool,
    preferred_audio: &str,
    concurrency: usize,
    live_max_minutes: u64,
) -> Result<PathBuf, String> {
    let _network = set_media_network_scope(Some(entry_network_scope(url, proxy)));
    super::with_media_headers(url, headers, || {
        download_dash_scoped(
            url,
            headers,
            proxy,
            task_dir,
            control,
            preferred_bandwidth,
            preferred_height,
            preferred_variant_id,
            download_subtitles,
            preferred_audio,
            concurrency,
            live_max_minutes,
        )
    })
}

fn load_mpd(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
) -> Result<(DashManifest, String), String> {
    let (status, body, final_url) =
        fetch_manifest_bytes(url, headers, proxy, false, super::MAX_MANIFEST_BYTES)
            .map_err(|error| error.to_string())?;
    if status != 200 && status != 206 {
        return Err(format!("DASH manifest HTTP {status}"));
    }
    let xml = String::from_utf8(body).map_err(|_| "DASH 清单不是 UTF-8")?;
    let clock_offset = utc_timing_offset(&xml, &final_url, headers, proxy);
    let mut manifest = parse_mpd_at(&xml, &final_url, local_clock()? + clock_offset)?;
    manifest.clock_offset = clock_offset;
    Ok((manifest, xml))
}

#[allow(clippy::too_many_arguments)]
fn download_dash_scoped(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    task_dir: &Path,
    control: &Path,
    preferred_bandwidth: u64,
    preferred_height: u32,
    preferred_variant_id: &str,
    download_subtitles: bool,
    preferred_audio: &str,
    concurrency: usize,
    live_max_minutes: u64,
) -> Result<PathBuf, String> {
    let (manifest, xml) = load_mpd(url, headers, proxy)?;
    let mut vod = DashCheckpoint::load(task_dir);
    fs::create_dir_all(task_dir).map_err(|error| error.to_string())?;
    if manifest.dynamic || live_dash_state_path(task_dir).is_file() {
        report_dash_tracks_progress(task_dir, 0, 0, 0, true);
        return download_live_dash(
            manifest,
            xml,
            url,
            headers,
            proxy,
            task_dir,
            control,
            preferred_bandwidth,
            preferred_height,
            preferred_variant_id,
            download_subtitles,
            preferred_audio,
            live_max_minutes,
            &mut vod,
        );
    }

    // 后续 Period 跟随首个 Period 的轨道选择。
    let first_period: Vec<_> = manifest
        .representations
        .iter()
        .filter(|item| item.period == 0)
        .cloned()
        .collect();
    let video = select_video(
        &first_period,
        preferred_bandwidth,
        preferred_height,
        preferred_variant_id,
    )
    .cloned()
    .map(|track| {
        expand_periods(
            &manifest,
            track,
            preferred_variant_id,
            headers,
            proxy,
            control,
        )
    })
    .transpose()?;
    let audio = select_audio(&first_period, preferred_audio)
        .cloned()
        .map(|track| expand_periods(&manifest, track, "", headers, proxy, control))
        .transpose()?;
    let subtitles = if download_subtitles {
        select_subtitles(&first_period)
            .into_iter()
            .filter_map(|track| expand_periods(&manifest, track, "", headers, proxy, control).ok())
            .filter(|track| track.init_markers.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    if read_control(control) != "run" {
        return Err(control_stop_error(control));
    }
    let track = video
        .as_ref()
        .or(audio.as_ref())
        .ok_or("DASH has no audio or video representation")?;
    if video
        .iter()
        .chain(audio.iter())
        .any(|item| item.media.is_empty())
    {
        return Err("DASH representation produced no media segments".into());
    }
    let total = video
        .iter()
        .chain(audio.iter())
        .map(|track| (usize::from(track.init.is_some()) + track.media.len()) as u64)
        .sum();
    let (files, merged_audio) = download_dash_primary(
        track,
        video.is_some(),
        task_dir,
        headers,
        proxy,
        control,
        &mut vod,
        audio.as_ref().filter(|_| video.is_some()),
        total,
        concurrency,
    )?;
    write_dash_playlist(task_dir, &files)?;
    let matroska = video.iter().chain(audio.iter()).any(is_webm);
    finish_dash(
        task_dir,
        matroska,
        merged_audio.map(|path| (path, 0.0)),
        subtitles,
        headers,
        proxy,
        control,
        &mut vod,
    )
}

fn is_webm(item: &Representation) -> bool {
    item.mime.to_ascii_lowercase().contains("webm")
}

fn merge_dash_audio(task_dir: &Path, control: &Path, webm: bool) -> Result<PathBuf, String> {
    crate::http_engine::write_media_merging(&task_dir.join("progress.json"));
    let dir = task_dir.join("audio");
    let output = dir.join(if webm { "merged.mka" } else { "merged.m4a" });
    crate::media::merge::merge_with_ffmpeg_opts(&dir, &output, control, false)?;
    Ok(output)
}

fn track_kind(item: &Representation) -> u8 {
    if is_subtitle(item) {
        2
    } else if is_audio(item) {
        1
    } else if is_video(item) {
        0
    } else {
        3
    }
}

#[allow(clippy::too_many_arguments)]
fn download_dash_primary(
    track: &Representation,
    video: bool,
    task_dir: &Path,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    vod: &mut DashCheckpoint,
    audio: Option<&Representation>,
    total: u64,
    concurrency: usize,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), String> {
    let kind = if video { "video" } else { "audio" };
    let mut files = Vec::new();
    if let Some(init) = &track.init {
        files.push(resume_or_fetch(
            init,
            track.init_range,
            headers,
            proxy,
            &task_dir.join("init.mp4"),
            control,
            task_dir,
            "init",
            if video { "init" } else { "audio-init" },
            &track.id,
            &track.mime,
            true,
            vod,
            RetryPolicy::vod(),
        )?);
    }
    let mut offset = files.len();
    if track.whole_file && offset == 0 && track.media.len() == 1 {
        // Older versions gave the whole file slot 1 when they downloaded a
        // separate copy of the initialization bytes before it.
        let reusable = |index: usize| {
            let slot = segment_file_name(index, track, 0);
            let size = task_dir
                .join(&slot)
                .metadata()
                .ok()
                .filter(|meta| meta.is_file())
                .map_or(0, |meta| meta.len());
            let identity = dash_file_identity(
                kind,
                &index.to_string(),
                &track.id,
                &track.media[0],
                track.media_ranges[0],
                &track.mime,
            );
            vod.can_reuse(&slot, &identity, size)
        };
        if reusable(1) && !reusable(0) {
            offset = 1;
        }
    }
    let planned: Vec<_> = (0..track.media.len())
        .map(|index| task_dir.join(segment_file_name(index + offset, track, index)))
        .collect();
    let audio_dir = task_dir.join("audio");
    let mut audio_files = Vec::new();
    if let Some(audio) = audio {
        fs::create_dir_all(&audio_dir).map_err(|error| error.to_string())?;
        if let Some(init) = &audio.init {
            audio_files.push(resume_or_fetch(
                init,
                audio.init_range,
                headers,
                proxy,
                &audio_dir.join("init.mp4"),
                control,
                task_dir,
                "init",
                "audio-init",
                &audio.id,
                &audio.mime,
                true,
                vod,
                RetryPolicy::vod(),
            )?);
        }
    }
    let audio_planned: Vec<_> = audio
        .map(|track| {
            (0..track.media.len())
                .map(|index| audio_dir.join(segment_file_name(index, track, index)))
                .collect()
        })
        .unwrap_or_default();
    let mut missing = HashMap::new();
    let mut invalidated = false;
    let mut downloaded_bytes: u64 = files
        .iter()
        .chain(audio_files.iter())
        .map(|path| path.metadata().map(|m| m.len()).unwrap_or(0))
        .sum();
    let mut completed_segments: u64 = (files.len() + audio_files.len()) as u64;
    for (rep, paths, kind, offset) in std::iter::once((track, &planned, kind, offset))
        .chain(audio.map(|rep| (rep, &audio_planned, "audio", 0)))
    {
        for (index, path) in paths.iter().enumerate() {
            let identity = dash_file_identity(
                kind,
                &(index + offset).to_string(),
                &rep.id,
                &rep.media[index],
                rep.media_ranges[index],
                &rep.mime,
            );
            let slot = relative_posix(task_dir, path);
            let size = path.metadata().map(|m| m.len()).unwrap_or(0);
            if vod.can_reuse(&slot, &identity, size) {
                super::preview::mark_ready(task_dir, path)?;
                downloaded_bytes = downloaded_bytes.saturating_add(size);
                completed_segments = completed_segments.saturating_add(1);
            } else {
                invalidated |= vod.records.remove(&slot).is_some();
                super::preview::reset_ready(task_dir, path)?;
                missing.insert(path.clone(), identity);
            }
        }
    }
    // Persist all invalidations before the first replacement is published.
    if invalidated {
        vod.save(task_dir)?;
    }
    let _ = super::preview::flush_ready(task_dir);
    let all: Vec<_> = files.iter().chain(planned.iter()).cloned().collect();
    let mut preview = write_dash_preview_track(
        &task_dir.join("preview-video.m3u8"),
        &all,
        &track.media_durations,
        true,
    )?;
    let all_audio: Vec<_> = audio_files.iter().chain(&audio_planned).cloned().collect();
    if let Some(audio) = audio {
        preview &= write_dash_preview_track(
            &audio_dir.join("preview-audio.m3u8"),
            &all_audio,
            &audio.media_durations,
            true,
        )?;
    }
    let mut preview_master_written = false;
    let first_segments_ready = |task_dir: &Path| {
        let first_video_ready = planned.first().is_some_and(|path| {
            super::preview::is_ready(task_dir, &relative_posix(task_dir, path))
        });
        let first_audio_ready = audio.is_none()
            || audio_planned.first().is_some_and(|path| {
                super::preview::is_ready(task_dir, &relative_posix(task_dir, path))
            });
        first_video_ready && first_audio_ready
    };
    if preview && first_segments_ready(task_dir) {
        write_dash_preview_master(task_dir, audio.is_some())?;
        preview_master_written = true;
    }
    if completed_segments > 0 {
        report_dash_tracks_progress(task_dir, downloaded_bytes, completed_segments, total, false);
    }
    let durations: Vec<_> = (0..planned.len())
        .map(|index| track.media_durations.get(index).copied().unwrap_or(1.0))
        .collect();
    let audio_durations: Vec<_> = (0..audio_planned.len())
        .map(|index| {
            audio
                .and_then(|track| track.media_durations.get(index))
                .copied()
                .unwrap_or(1.0)
        })
        .collect();
    let work_queue: std::collections::VecDeque<(bool, usize, String)> =
        super::preview::segment_order(&durations, &audio_durations)
            .into_iter()
            .filter_map(|(is_audio, index)| {
                let path = if is_audio {
                    &audio_planned[index]
                } else {
                    &planned[index]
                };
                missing
                    .remove(path)
                    .map(|identity| (is_audio, index, identity))
            })
            .collect();
    if !work_queue.is_empty() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::Mutex;

        let worker_count = concurrency.clamp(1, 16).min(work_queue.len()).max(1);
        let pending = Mutex::new(work_queue);
        let failed = AtomicBool::new(false);
        let first_error: Mutex<Option<String>> = Mutex::new(None);
        let downloaded_bytes = AtomicU64::new(downloaded_bytes);
        let completed_segments = AtomicU64::new(completed_segments);
        let progress_lock = Mutex::new(());
        let preview_written = Mutex::new(preview_master_written);
        let network_scope = media_network_scope();
        let replay = crate::credentials::scoped_replay_json();
        let throttle = crate::net_policy::current_throttle_context();

        std::thread::scope(|scope| {
            let (sender, receiver) = std::sync::mpsc::sync_channel(worker_count * 2);
            let writer = scope.spawn(move || commit_vod_segments(receiver, task_dir, vod));
            let mut workers = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let worker_sender = sender.clone();
                let network_scope = network_scope.clone();
                let replay = replay.clone();
                let network_policy = crate::net_policy::current_network_policy();
                let throttle = throttle.clone();
                let pending = &pending;
                let failed = &failed;
                let first_error = &first_error;
                let downloaded_bytes = &downloaded_bytes;
                let completed_segments = &completed_segments;
                let progress_lock = &progress_lock;
                let preview_written = &preview_written;
                let planned = &planned;
                let audio_planned = &audio_planned;
                let first_segments_ready = &first_segments_ready;
                workers.push(scope.spawn(move || {
                    let _network = set_media_network_scope(network_scope);
                    crate::net_policy::with_network_policy(network_policy, || {
                        crate::net_policy::with_throttle_context(throttle, || {
                            crate::with_replay_json(&replay, || {
                                let record_error = |error: String| {
                                    failed.store(true, Ordering::Release);
                                    if let Ok(mut queue) = pending.lock() {
                                        queue.clear();
                                    }
                                    if let Ok(mut slot) = first_error.lock() {
                                        match slot.as_deref() {
                                            None => *slot = Some(error),
                                            Some("paused") if error == "canceled" => {
                                                *slot = Some(error);
                                            }
                                            _ => {}
                                        }
                                    }
                                };
                                loop {
                                    if failed.load(Ordering::Acquire) {
                                        break;
                                    }
                                    if read_control(control) != "run" {
                                        record_error(control_stop_error(control));
                                        break;
                                    }
                                    let next = {
                                        let Ok(mut queue) = pending.lock() else {
                                            record_error("DASH segment queue lock poisoned".into());
                                            break;
                                        };
                                        if failed.load(Ordering::Acquire) {
                                            break;
                                        }
                                        if let Some(priority) =
                                            super::preview::priority_file(task_dir)
                                        {
                                            if let Some(position) =
                                                queue.iter().position(|(is_audio, index, _)| {
                                                    (if *is_audio {
                                                        &audio_planned[*index]
                                                    } else {
                                                        &planned[*index]
                                                    }) == &priority
                                                })
                                            {
                                                queue.rotate_left(position);
                                            }
                                        }
                                        queue.pop_front()
                                    };
                                    let Some((is_audio, index, identity)) = next else {
                                        break;
                                    };
                                    let (rep, path) = if is_audio {
                                        let Some(audio_rep) = audio else {
                                            record_error(
                                                "DASH audio representation missing".into(),
                                            );
                                            break;
                                        };
                                        (audio_rep, &audio_planned[index])
                                    } else {
                                        (track, &planned[index])
                                    };
                                    let init = rep.init_markers.contains(&index);
                                    if let Err(error) = save_dash_segment_with_retry(
                                        &rep.media[index],
                                        headers,
                                        proxy,
                                        path,
                                        control,
                                        rep.media_ranges[index]
                                            .map(|range| (range.start, range.length)),
                                        init,
                                        RetryPolicy::vod(),
                                    ) {
                                        record_error(error.into());
                                        break;
                                    }
                                    let size = match path.metadata() {
                                        Ok(meta) => meta.len(),
                                        Err(error) => {
                                            record_error(error.to_string());
                                            break;
                                        }
                                    };
                                    if worker_sender
                                        .send(LandedSegment {
                                            path: path.clone(),
                                            identity,
                                            size,
                                            init,
                                        })
                                        .is_err()
                                    {
                                        record_error(
                                            "DASH segment checkpoint worker stopped".into(),
                                        );
                                        break;
                                    }
                                    if let Err(error) = super::preview::mark_ready(task_dir, path) {
                                        record_error(error);
                                        break;
                                    }
                                    downloaded_bytes.fetch_add(size, Ordering::AcqRel);
                                    completed_segments.fetch_add(1, Ordering::AcqRel);
                                    if let Ok(_guard) = progress_lock.lock() {
                                        report_dash_tracks_progress(
                                            task_dir,
                                            downloaded_bytes.load(Ordering::Acquire),
                                            completed_segments.load(Ordering::Acquire),
                                            total,
                                            false,
                                        );
                                    }
                                    if preview {
                                        if let Ok(mut written) = preview_written.lock() {
                                            if !*written && first_segments_ready(task_dir) {
                                                if let Err(error) = write_dash_preview_master(
                                                    task_dir,
                                                    audio.is_some(),
                                                ) {
                                                    record_error(error);
                                                    break;
                                                }
                                                *written = true;
                                            }
                                        }
                                    }
                                }
                            });
                        });
                    });
                }));
            }
            drop(sender);
            let mut worker_panicked = false;
            for worker in workers {
                if worker.join().is_err() {
                    worker_panicked = true;
                }
            }
            let writer_result = writer
                .join()
                .map_err(|_| "DASH segment checkpoint worker panicked".to_owned())?;
            let _ = super::preview::flush_ready(task_dir);
            if read_control(control) == "cancel" {
                return Err("canceled".into());
            }
            let recorded_error = first_error
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if recorded_error.as_deref() == Some("canceled") {
                return Err("canceled".into());
            }
            writer_result?;
            if worker_panicked {
                return Err("DASH segment worker panicked".into());
            }
            if let Some(error) = recorded_error {
                if read_control(control) == "cancel" {
                    return Err("canceled".into());
                }
                return Err(error);
            }
            if read_control(control) != "run" {
                return Err(control_stop_error(control));
            }
            Ok(())
        })?;
    } else if read_control(control) == "cancel" {
        return Err("canceled".into());
    } else if read_control(control) != "run" {
        return Err(control_stop_error(control));
    }
    // 下载优先级不改变最终拼接顺序。
    let merged_audio = if let Some(audio) = audio {
        write_dash_playlist(&audio_dir, &all_audio)?;
        Some(merge_dash_audio(task_dir, control, is_webm(audio))?)
    } else {
        None
    };
    Ok((all, merged_audio))
}

#[allow(clippy::too_many_arguments)]
fn finish_dash(
    task_dir: &Path,
    matroska: bool,
    audio_merged: Option<(PathBuf, f64)>,
    subtitles: Vec<Representation>,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    vod: &mut DashCheckpoint,
) -> Result<PathBuf, String> {
    crate::http_engine::write_media_merging(&task_dir.join("progress.json"));
    // MP4 装不下 WebM 的 VP9/Opus/Vorbis，改用 Matroska 原样封装。
    let extension = if matroska { "mkv" } else { "mp4" };
    let output = task_dir.join(format!("merged.{extension}"));
    let has_external_audio = audio_merged.is_some();
    crate::media::merge::merge_with_ffmpeg_opts(task_dir, &output, control, !has_external_audio)?;
    let published = if let Some((audio, offset)) = audio_merged {
        let muxed = task_dir.join(format!("muxed.{extension}"));
        crate::media::merge::mux_av_with_offset(
            &output,
            Some(&audio),
            &[],
            &muxed,
            control,
            offset,
        )?;
        let _ = fs::remove_file(&output);
        let _ = fs::remove_file(&audio);
        muxed
    } else {
        output
    };
    save_dash_subtitles(task_dir, &subtitles, headers, proxy, control, vod);
    Ok(published)
}

fn merge_sub_track(tracks: &mut Vec<Representation>, incoming: &Representation) -> bool {
    if let Some(existing) = tracks.iter_mut().find(|item| {
        item.id == incoming.id && item.lang == incoming.lang && item.mime == incoming.mime
    }) {
        let mut changed = false;
        if existing.init.is_none() && incoming.init.is_some() {
            existing.init = incoming.init.clone();
            existing.init_range = incoming.init_range;
            changed = true;
        }
        for (index, media) in incoming.media.iter().enumerate() {
            let range = incoming.media_ranges[index];
            let incoming_key = live_dash_url_key(media);
            if !existing
                .media
                .iter()
                .zip(&existing.media_ranges)
                .any(|(url, saved)| live_dash_url_key(url) == incoming_key && *saved == range)
            {
                existing.media_durations.resize(existing.media.len(), 1.0);
                existing.media.push(media.clone());
                existing.media_ranges.push(range);
                existing
                    .media_durations
                    .push(incoming.media_durations.get(index).copied().unwrap_or(1.0));
                changed = true;
            }
        }
        return changed;
    }
    let mut initial = incoming.clone();
    initial.media.clear();
    initial.media_ranges.clear();
    initial.media_durations.clear();
    for (index, media) in incoming.media.iter().enumerate() {
        let range = incoming.media_ranges[index];
        let incoming_key = live_dash_url_key(media);
        if !initial
            .media
            .iter()
            .zip(&initial.media_ranges)
            .any(|(url, saved)| live_dash_url_key(url) == incoming_key && *saved == range)
        {
            initial.media.push(media.clone());
            initial.media_ranges.push(range);
            initial
                .media_durations
                .push(incoming.media_durations.get(index).copied().unwrap_or(1.0));
        }
    }
    tracks.push(initial);
    true
}

fn read_control(path: &Path) -> String {
    // 运行任务读进程内令牌，未注册路径仍读控制文件（行为不变）。
    crate::task_control::read_word(path)
}

/// A stopped control value is not a valid completion.
///
/// The HLS segment loop returns `Err("paused")` / `Err("canceled")`; DASH used
/// to `break` out of its segment loops and then fall straight into
/// `finish_dash`, which merges only the segments fetched so far and returns
/// `Ok`.  A pause or cancel on a static VOD task therefore produced a truncated
/// `merged.mp4` reported as a successful download.
fn control_stop_error(control: &Path) -> String {
    match read_control(control).as_str() {
        "pause" => "paused".to_string(),
        "finish" => "finish".to_string(),
        _ => "canceled".to_string(),
    }
}

fn report_dash_tracks_progress(
    task_dir: &Path,
    downloaded: u64,
    completed: u64,
    total: u64,
    live: bool,
) {
    crate::http_engine::write_media_progress(
        &task_dir.join("progress.json"),
        downloaded,
        completed,
        total,
        live,
    );
}

fn is_subtitle(item: &Representation) -> bool {
    let content = item.content_type.to_ascii_lowercase();
    let mime = item.mime.to_ascii_lowercase();
    let codecs = item.codecs.to_ascii_lowercase();
    matches!(content.as_str(), "text" | "subtitle" | "subtitles")
        || mime.starts_with("text/")
        || mime == "application/ttml+xml"
        || (mime == "application/mp4" && (codecs.starts_with("stpp") || codecs.starts_with("wvtt")))
        || codecs.starts_with("stpp")
        || codecs.starts_with("wvtt")
}

fn is_audio(item: &Representation) -> bool {
    if is_subtitle(item) {
        return false;
    }
    let mime = item.mime.to_ascii_lowercase();
    if mime.starts_with("audio/") {
        return true;
    }
    if !mime.is_empty() {
        return false;
    }
    if item.content_type.eq_ignore_ascii_case("audio") {
        return true;
    }
    let codecs = item.codecs.to_ascii_lowercase();
    codecs.starts_with("mp4a")
        || codecs.starts_with("opus")
        || codecs.starts_with("vorbis")
        || codecs.starts_with("ac-3")
        || codecs.starts_with("ec-3")
        || codecs.starts_with("flac")
}

fn is_video(item: &Representation) -> bool {
    if is_subtitle(item) || is_audio(item) {
        return false;
    }
    if item.content_type.eq_ignore_ascii_case("image") {
        return false;
    }
    let mime = item.mime.to_ascii_lowercase();
    if mime.starts_with("video/") {
        return true;
    }
    if mime.starts_with("audio/")
        || mime.starts_with("text/")
        || mime.starts_with("application/")
        || mime.starts_with("image/")
    {
        return false;
    }
    item.height > 0 || mime.is_empty()
}

fn select_audio<'a>(
    representations: &'a [Representation],
    preferred: &str,
) -> Option<&'a Representation> {
    let tracks: Vec<&Representation> = representations
        .iter()
        .filter(|item| is_audio(item))
        .collect();
    if !preferred.trim().is_empty() {
        if let Some(hit) = tracks.iter().copied().find(|item| {
            item.id.eq_ignore_ascii_case(preferred)
                || item.label.eq_ignore_ascii_case(preferred)
                || item.lang.eq_ignore_ascii_case(preferred)
        }) {
            return Some(hit);
        }
    }
    tracks.into_iter().max_by_key(|item| item.bandwidth)
}

fn select_subtitles(representations: &[Representation]) -> Vec<Representation> {
    representations
        .iter()
        .filter(|item| is_subtitle(item))
        .cloned()
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
