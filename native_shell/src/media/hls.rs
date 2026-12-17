//! HLS / LL-HLS downloader. Segments use the HTTP engine; mux is local.

mod manifest;
pub use manifest::audio_choices;
pub use manifest::parse_playlist;
pub use manifest::select_audio_track;
pub use manifest::select_subtitles;
pub use manifest::select_variant_for;
pub use manifest::variant_choices;
pub use manifest::InitMap;
pub use manifest::MediaKey;
pub use manifest::Playlist;
pub use manifest::Rendition;
pub use manifest::Segment;
use manifest::*;
mod timeline;
use timeline::*;
mod live_reload;
use live_reload::*;
mod segments;
use segments::*;
mod audio;
use audio::*;
mod subtitles;
use subtitles::*;
mod checkpoint;
use super::checkpoint::{sync_segment_files, write_text_atomic, SegmentBatch};
use super::identity::stable_media_url;
use super::playlist_leaf;
use super::retry::{sleep_checked, RetryPolicy, SegmentError, MAX_CONSECUTIVE_SKIPS};
use super::transfer::{
    is_live_gap_error, is_retryable_live_manifest_error, is_retryable_segment_error, save_segment,
};
pub(crate) use checkpoint::vod_segment_identity;
use checkpoint::*;

use crate::http_engine::{
    entry_network_scope, extract_http_status, fetch_hls_bytes_limited, fetch_manifest_bytes,
    media_network_scope, public_entry, retryable_http_status, set_media_network_scope,
    validate_media_target, EngineError,
};
use crate::media::merge::{concat_files, mux_av_with_offset};
use crate::media::subtitles::{
    has_cues, merge_webvtt_entries, sanitize_label, unique_subtitle_label, webvtt_to_srt,
    WebVttSegment,
};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct HlsDownloadOptions {
    pub live: bool,
    pub concurrency: usize,
    pub preferred_bandwidth: u64,
    pub preferred_height: u32,
    pub preferred_variant_id: String,
    pub preferred_audio: String,
    pub skip_ads: bool,
    pub download_subtitles: bool,
    pub live_max_minutes: u64,
    pub progress: Option<PathBuf>,
    /// 纯 TS 点播（可直接拼接）时，拼接后用 FFmpeg 无损重封装为真正的 MP4。
    /// 默认开启；若未安装 FFmpeg 或重封装失败则自动回退保留已拼接 TS。
    pub remux_ts_to_mp4: bool,
}

impl Default for HlsDownloadOptions {
    fn default() -> Self {
        Self {
            live: false,
            concurrency: 8,
            preferred_bandwidth: 0,
            preferred_height: 0,
            preferred_variant_id: String::new(),
            preferred_audio: String::new(),
            skip_ads: true,
            download_subtitles: true,
            live_max_minutes: 0,
            progress: None,
            remux_ts_to_mp4: true,
        }
    }
}

#[derive(Debug, Clone)]
struct TimelineEntry {
    identity: String,
    uri: String,
    media_sequence: u64,
    part_index: Option<u64>,
    path: PathBuf,
    duration: f64,
    discontinuity: bool,
    init_map_path: Option<PathBuf>,
}

#[derive(Default)]
struct LiveTimeline {
    entries: Vec<TimelineEntry>,
    next_slot: usize,
    sequence_offset: u64,
    pending_epoch_discontinuity: bool,
    /// Identities of live segments given up on in this run; never persisted,
    /// so a resumed run may try them again while the window still has them.
    skipped: HashSet<String>,
    consecutive_skips: usize,
    /// Program date-time of the first recorded segment, to line up a live
    /// audio rendition recorded on its own timeline.
    first_program_date: Option<f64>,
    /// Segments recorded since `live_state.json` and `local.m3u8` were last written.
    unsaved: usize,
    last_saved: Option<std::time::Instant>,
}

/// Live state is written every this many segments or this often, and always
/// on pause, finish, error and exit.
const LIVE_SAVE_EVERY_SEGMENTS: usize = 10;
const LIVE_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

struct PreparedSegment {
    segment: Segment,
    identity: String,
    timeline_sequence: u64,
    slot: usize,
    path: PathBuf,
    init_map_path: Option<PathBuf>,
    key_bytes: Option<Vec<u8>>,
    needs_download: bool,
}

#[derive(Clone, Copy)]
struct LiveControl<'a> {
    control: &'a Path,
    parent_control: Option<&'a Path>,
    finishing: Option<&'a AtomicBool>,
}

impl<'a> LiveControl<'a> {
    fn direct(control: &'a Path) -> Self {
        Self {
            control,
            parent_control: None,
            finishing: None,
        }
    }

    fn effective_action(&self) -> String {
        if let Some(parent) = self.parent_control {
            match read_control(parent).as_str() {
                "cancel" => return "cancel".into(),
                "pause" => return "pause".into(),
                _ => {}
            }
        }
        let raw = read_control(self.control);
        if raw == "cancel"
            && self
                .finishing
                .is_some_and(|finishing| finishing.load(Ordering::SeqCst))
        {
            return "finish".into();
        }
        raw
    }

    fn merge_control(&self) -> &'a Path {
        self.parent_control.unwrap_or(self.control)
    }
}

struct SegmentWork {
    segment: Segment,
    path: PathBuf,
    key_bytes: Option<Vec<u8>>,
}

/// Staging name of the concatenated TS before the optional MP4 remux.
pub(crate) const REMUX_STAGING_TS: &str = "merged.ts";

pub(crate) fn download_hls_observed(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    task_dir: &Path,
    control: &Path,
    options: HlsDownloadOptions,
    resolved: impl FnOnce(bool) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let _network = set_media_network_scope(Some(entry_network_scope(url, proxy)));
    super::with_media_headers(url, headers, || {
        download_hls_scoped_with_control(
            url,
            headers,
            proxy,
            task_dir,
            LiveControl::direct(control),
            options,
            true,
            resolved,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn download_hls_scoped_with_control(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    task_dir: &Path,
    live_ctl: LiveControl<'_>,
    options: HlsDownloadOptions,
    allow_external_audio: bool,
    resolved: impl FnOnce(bool) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let control = live_ctl.control;
    fs::create_dir_all(task_dir).map_err(|error| error.to_string())?;
    let saved_timeline = LiveTimeline::load(task_dir);
    let load_initial = |target: &str| -> Result<Option<Playlist>, String> {
        let loaded = load_playlist(target, headers, proxy);
        match live_ctl.effective_action().as_str() {
            "cancel" => Err("canceled".into()),
            "pause" => Err("paused".into()),
            "finish" if options.live || !saved_timeline.entries.is_empty() => Ok(None),
            _ => loaded.map(Some),
        }
    };
    let mut current = url.to_string();
    let mut initial_playlist = load_initial(&current)?;
    let mut audio_uri = None;
    let mut subtitle_tracks = Vec::new();
    if let Some(ref master) = initial_playlist {
        if master.is_master {
            let variant = select_variant_for(
                master,
                options.preferred_bandwidth,
                options.preferred_height,
                &options.preferred_variant_id,
            )
            .ok_or_else(|| "HLS master has no variants".to_string())?;
            audio_uri = select_audio_track(master, variant, &options.preferred_audio)
                .and_then(|track| track.uri.clone());
            if !allow_external_audio && audio_uri.is_some() {
                return Err("HLS 音轨不支持继续引用外部音轨".into());
            }
            if options.download_subtitles {
                subtitle_tracks = select_subtitles(master, variant);
            }
            current = variant.uri.clone();
            initial_playlist = load_initial(&current)?;
        }
    }
    let finish_before_playlist = initial_playlist.is_none();
    let mut playlist = initial_playlist.unwrap_or(Playlist {
        document_url: current.clone(),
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
    });
    if playlist.is_master {
        return Err("HLS 变体不支持嵌套主清单".into());
    }
    // 主清单和 URL 都不能证明直播类型；以最终媒体清单及已有录制状态为准。
    let live = !playlist.end_list || !saved_timeline.entries.is_empty();
    // Expose recording controls before fetching a slow first segment or key.
    if live {
        if let Some(progress) = options.progress.as_deref() {
            crate::http_engine::write_media_progress(progress, 0, 0, 0, true);
        }
    }
    resolved(live)?;
    apply_ad_policy(&mut playlist, options.skip_ads);
    let has_external_audio = audio_uri.is_some();
    let mut audio_merged = None;
    let audio_dir = task_dir.join("audio");
    let mut audio_vod = VodCheckpoint::load(&audio_dir);
    let mut audio_prepared = Vec::new();
    let mut audio_target_duration = 1.0;
    if !live {
        if let Some(audio) = audio_uri.take() {
            let mut audio_playlist = load_playlist(&audio, headers, proxy)?;
            if audio_playlist.is_master {
                let variant = select_variant_for(&audio_playlist, 0, 0, "")
                    .ok_or("HLS audio master has no variants")?;
                audio_playlist = load_playlist(&variant.uri, headers, proxy)?;
            }
            if audio_playlist.is_master {
                return Err("HLS 音轨不支持嵌套主清单".into());
            }
            apply_ad_policy(&mut audio_playlist, options.skip_ads);
            fs::create_dir_all(audio_dir.join("segments")).map_err(|error| error.to_string())?;
            audio_target_duration = audio_playlist.target_duration;
            audio_prepared = prepare_segments(
                pending_segments(&audio_playlist, &[]),
                headers,
                proxy,
                &audio_dir,
                control,
                false,
                0,
                &audio_vod,
                &mut 0,
                &mut HashMap::new(),
                &mut HashMap::new(),
            )?;
            if audio_prepared.is_empty() {
                return Err("HLS audio track has no downloadable segments".into());
            }
        }
    }
    let seg_dir = task_dir.join("segments");
    fs::create_dir_all(&seg_dir).map_err(|error| error.to_string())?;
    let mut vod = VodCheckpoint::load(task_dir);
    let mut timeline = if live {
        saved_timeline
    } else {
        LiveTimeline::default()
    };
    let mut key_cache = HashMap::new();
    let mut map_cache = HashMap::new();
    for entry in &timeline.entries {
        if let Some(path) = &entry.init_map_path {
            map_cache.insert(path.to_string_lossy().to_string(), path.clone());
        }
    }
    let mut recorded_duration: f64 = timeline.entries.iter().map(|entry| entry.duration).sum();
    let live_limit = if live && options.live_max_minutes > 0 {
        Some(options.live_max_minutes as f64 * 60.0)
    } else {
        None
    };
    let mut live_audio = if live && !finish_before_playlist {
        audio_uri.as_ref().map(|uri| {
            LiveAudioRecorder::start_with_parent(
                uri,
                headers,
                proxy,
                task_dir,
                control,
                options.skip_ads,
                options.concurrency,
            )
        })
    } else {
        None
    };
    let mut live_subs = if live && options.download_subtitles {
        if finish_before_playlist && subtitle_tracks.is_empty() {
            LiveSubSession::load_saved(task_dir)
        } else {
            LiveSubSession::load(task_dir, &subtitle_tracks)
        }
    } else {
        LiveSubSession::default()
    };
    loop {
        if finish_before_playlist {
            break;
        }
        match live_ctl.effective_action().as_str() {
            "cancel" => return Err("canceled".into()),
            "pause" => {
                if live {
                    timeline.persist(task_dir, playlist.target_duration)?;
                }
                return Err("paused".into());
            }
            "finish" if live => break,
            _ => {}
        }
        if live && options.download_subtitles {
            live_subs.capture(headers, proxy, task_dir, control);
        }
        if live {
            timeline.observe_playlist(&playlist);
        }
        let mut pending = if live {
            pending_live_segments(&playlist, &timeline)
        } else {
            pending_segments(&playlist, &timeline.entries)
        };
        if let Some(limit) = live_limit {
            let mut remaining = (limit - recorded_duration).max(0.0);
            pending.retain(|segment| {
                if remaining <= 0.0 {
                    return false;
                }
                remaining -= segment.duration.max(0.0);
                true
            });
        }
        let prepared = match prepare_segments(
            pending,
            headers,
            proxy,
            task_dir,
            control,
            live,
            timeline.sequence_offset,
            &vod,
            &mut timeline.next_slot,
            &mut key_cache,
            &mut map_cache,
        ) {
            Ok(prepared) => prepared,
            Err(_) if live_ctl.effective_action() == "cancel" => return Err("canceled".into()),
            Err(stop) if live && (stop == "finish" || live_ctl.effective_action() == "finish") => {
                break
            }
            Err(stop) if live && (stop == "paused" || live_ctl.effective_action() == "pause") => {
                timeline.persist(task_dir, playlist.target_duration)?;
                return Err("paused".into());
            }
            Err(error) => {
                if live {
                    let _ = timeline.persist(task_dir, playlist.target_duration);
                }
                return Err(error);
            }
        };
        let previewable = !live
            && !prepared
                .iter()
                .chain(&audio_prepared)
                .any(|item| item.segment.is_part);
        if previewable {
            let marker_root = control.parent().unwrap_or(task_dir);
            let mut ready_maps = HashSet::new();
            for item in prepared.iter().chain(&audio_prepared) {
                if item.needs_download {
                    super::preview::reset_ready(marker_root, &item.path)?;
                } else {
                    super::preview::mark_ready(marker_root, &item.path)?;
                }
                if let Some(map) = item
                    .init_map_path
                    .as_ref()
                    .filter(|map| ready_maps.insert(*map))
                {
                    super::preview::mark_ready(marker_root, map)?;
                }
            }
            let _ = super::preview::flush_ready(marker_root);
            let entries: Vec<_> = prepared
                .iter()
                .map(|item| TimelineEntry {
                    identity: item.identity.clone(),
                    uri: stable_media_url(&item.segment.uri),
                    media_sequence: item.timeline_sequence,
                    part_index: item.segment.part_index,
                    path: item.path.clone(),
                    duration: item.segment.duration.max(0.0),
                    discontinuity: item.segment.discontinuity,
                    init_map_path: item.init_map_path.clone(),
                })
                .collect();
            // 完整时间轴供播放器定位；服务器在目标分片就绪前等待，不返回半个文件。
            write_text_atomic(
                &task_dir.join("preview-video.m3u8"),
                &timeline_playlist(playlist.target_duration, &entries, true),
            )?;
            if has_external_audio {
                let audio_entries = buffered_entries(&[], &audio_prepared, &HashSet::new(), false);
                write_text_atomic(
                    &audio_dir.join("preview-audio.m3u8"),
                    &timeline_playlist(audio_target_duration, &audio_entries, true),
                )?;
            }
        }
        if !live {
            // A slot about to be downloaded again must not keep an old record:
            // its new file is only synced at group commit, and an old record of
            // the same identity and size would vouch for an unsynced file.
            let mut forgot = false;
            for item in prepared.iter().filter(|item| item.needs_download) {
                forgot |= vod.forget(item.slot);
            }
            if forgot {
                vod.save(task_dir)?;
            }
            let mut forgot = false;
            for item in audio_prepared.iter().filter(|item| item.needs_download) {
                forgot |= audio_vod.forget(item.slot);
            }
            if forgot {
                audio_vod.save(&audio_dir)?;
            }
        }
        let durable_slots: HashMap<PathBuf, (bool, usize, String)> = prepared
            .iter()
            .map(|item| (item.path.clone(), (false, item.slot, item.identity.clone())))
            .chain(
                audio_prepared
                    .iter()
                    .map(|item| (item.path.clone(), (true, item.slot, item.identity.clone()))),
            )
            .collect();
        let checkpoints = Mutex::new((&mut vod, &mut audio_vod));
        let record_durable = |paths: &[PathBuf]| -> Result<(), String> {
            let mut guard = checkpoints
                .lock()
                .map_err(|_| "HLS checkpoint lock poisoned".to_string())?;
            let (video, audio) = &mut *guard;
            let (mut video_changed, mut audio_changed) = (false, false);
            for path in paths {
                if let Some((is_audio, slot, identity)) = durable_slots.get(path) {
                    if *is_audio {
                        audio.remember(*slot, identity, file_len(path));
                        audio_changed = true;
                    } else {
                        video.remember(*slot, identity, file_len(path));
                        video_changed = true;
                    }
                }
            }
            if video_changed {
                video.save(task_dir)?;
            }
            if audio_changed {
                audio.save(&audio_dir)?;
            }
            Ok(())
        };
        let preview_update = Mutex::new(((0usize, 0usize), std::time::Instant::now()));
        let (completed, skipped, stop_error) = download_prepared_segments(
            &prepared,
            &audio_prepared,
            headers,
            proxy,
            control,
            options.concurrency.max(1),
            options.progress.as_deref().map(|path| {
                (
                    path,
                    timeline
                        .entries
                        .iter()
                        .map(|entry| file_len(&entry.path))
                        .sum::<u64>(),
                    timeline.entries.len() as u64,
                    timeline.entries.len() as u64
                        + prepared.len() as u64
                        + audio_prepared.len() as u64,
                    live,
                )
            }),
            &|completed| {
                // 点播前缀可以持续追加；直播/LL-HLS 会替换 part，暂不暴露为 EVENT 预览。
                if !previewable {
                    return;
                }
                let video_ready = prepared
                    .iter()
                    .take_while(|item| !item.needs_download || completed.contains(&item.path))
                    .count();
                let audio_ready = audio_prepared
                    .iter()
                    .take_while(|item| !item.needs_download || completed.contains(&item.path))
                    .count();
                let ready = (video_ready, audio_ready);
                if let Ok(mut last) = preview_update.lock() {
                    if ready == last.0
                        || (last.0 .0 > 0
                            && (!has_external_audio || last.0 .1 > 0)
                            && ready != (prepared.len(), audio_prepared.len())
                            && last.1.elapsed() < std::time::Duration::from_millis(500))
                    {
                        return;
                    }
                    *last = (ready, std::time::Instant::now());
                }
                if has_external_audio {
                    if audio_ready == 0 {
                        return;
                    }
                    let entries = buffered_entries(&[], &audio_prepared, completed, true);
                    if let Err(error) =
                        write_timeline_playlist(&audio_dir, audio_target_duration, &entries, false)
                    {
                        eprintln!("HLS audio preview playlist update failed: {error}");
                        return;
                    }
                }
                if let Err(error) = write_buffered_preview(
                    task_dir,
                    &timeline.entries,
                    &prepared,
                    completed,
                    playlist.target_duration,
                    has_external_audio,
                ) {
                    eprintln!("HLS preview playlist update failed: {error}");
                }
            },
            (!live).then_some(&record_durable as DurableSegments<'_>),
            if live {
                RetryPolicy::live_segment(playlist.target_duration)
            } else {
                RetryPolicy::vod()
            },
        );
        if live {
            // Skipped segments leave a gap; landed ones are vouched for even when stopping.
            match timeline.record_batch(&prepared, &completed, &skipped) {
                Ok(delta) => recorded_duration += delta,
                Err(error) => {
                    timeline.persist(task_dir, playlist.target_duration)?;
                    return Err(error);
                }
            }
        }
        if let Some(error) = stop_error {
            // A stopping run must still vouch for the segments that landed:
            // `remember`/`save` used to sit after this call, so a pause threw
            // away the record of every completed segment and the resumed run
            // downloaded them again.
            if live {
                timeline.persist(task_dir, playlist.target_duration)?;
                let action = live_ctl.effective_action();
                if action == "cancel" {
                    return Err("canceled".into());
                }
                if action == "pause" || error == "paused" {
                    return Err("paused".into());
                }
                if error == "finish" || action == "finish" {
                    break;
                }
            } else {
                for item in prepared
                    .iter()
                    .filter(|item| completed.contains(&item.path))
                {
                    vod.remember(item.slot, &item.identity, file_len(&item.path));
                }
                let _ = vod.save(task_dir);
                if has_external_audio {
                    for item in audio_prepared
                        .iter()
                        .filter(|item| completed.contains(&item.path))
                    {
                        audio_vod.remember(item.slot, &item.identity, file_len(&item.path));
                    }
                    let _ = audio_vod.save(&audio_dir);
                }
                if live_ctl.effective_action() == "cancel" {
                    return Err("canceled".into());
                }
            }
            return Err(error);
        }
        if live {
            timeline.persist_throttled(task_dir, playlist.target_duration)?;
        } else {
            for prepared in prepared {
                vod.remember(prepared.slot, &prepared.identity, file_len(&prepared.path));
                recorded_duration += timeline.insert(TimelineEntry {
                    identity: prepared.identity,
                    uri: stable_media_url(&prepared.segment.uri),
                    media_sequence: prepared.timeline_sequence,
                    part_index: prepared.segment.part_index,
                    path: prepared.path,
                    duration: prepared.segment.duration.max(0.0),
                    discontinuity: prepared.segment.discontinuity,
                    init_map_path: prepared.init_map_path,
                });
            }
        }
        if !live {
            vod.save(task_dir)?;
        }
        if let Some(progress) = &options.progress {
            let downloaded: u64 = timeline
                .entries
                .iter()
                .map(|entry| file_len(&entry.path))
                .sum();
            let completed = (timeline.entries.len() + audio_prepared.len()) as u64;
            crate::http_engine::write_media_progress(
                progress,
                downloaded
                    + audio_prepared
                        .iter()
                        .map(|item| file_len(&item.path))
                        .sum::<u64>(),
                completed,
                completed,
                live,
            );
        }
        if live_limit.is_some_and(|limit| recorded_duration >= limit) {
            break;
        }
        if playlist.end_list || !live {
            break;
        }
        let previous_tail = playlist_tail(&playlist);
        let reloaded = if playlist.can_block_reload {
            reload_playlist(
                &current,
                headers,
                proxy,
                &playlist,
                control,
                RetryPolicy::live_manifest(playlist.target_duration),
            )
        } else {
            let wait = if playlist.part_target > 0.0 {
                playlist.part_target
            } else {
                (playlist.target_duration / 2.0).max(0.2)
            };
            wait_with_control(control, wait.min(6.0)).and_then(|()| {
                load_live_playlist_with_retry(
                    &current,
                    headers,
                    proxy,
                    control,
                    RetryPolicy::live_manifest(playlist.target_duration),
                )
            })
        };
        playlist = match reloaded {
            Ok(next) => next,
            Err(_) if live_ctl.effective_action() == "cancel" => return Err("canceled".into()),
            Err(stop) if stop == "finish" || live_ctl.effective_action() == "finish" => break,
            Err(stop) if stop == "paused" || live_ctl.effective_action() == "pause" => {
                timeline.persist(task_dir, playlist.target_duration)?;
                return Err("paused".into());
            }
            Err(error) => {
                if live {
                    let _ = timeline.persist(task_dir, playlist.target_duration);
                }
                return Err(error);
            }
        };
        apply_ad_policy(&mut playlist, options.skip_ads);
        match live_ctl.effective_action().as_str() {
            "cancel" => return Err("canceled".into()),
            "pause" => {
                timeline.persist(task_dir, playlist.target_duration)?;
                return Err("paused".into());
            }
            "finish" => break,
            _ => {}
        }
        if playlist.is_master {
            return Err("HLS 不支持将媒体清单切换为主清单".into());
        }
        if playlist.end_list {
            continue;
        }
        timeline.observe_playlist(&playlist);
        if playlist.can_block_reload
            && pending_live_segments(&playlist, &timeline).is_empty()
            && tail_position(playlist_tail(&playlist)) <= tail_position(previous_tail)
        {
            let poll = if playlist.target_duration.is_finite() {
                (playlist.target_duration / 2.0).clamp(0.2, 2.0)
            } else {
                0.5
            };
            match wait_with_control(control, poll) {
                Ok(()) => {}
                Err(_) if live_ctl.effective_action() == "cancel" => return Err("canceled".into()),
                Err(stop) if stop == "finish" || live_ctl.effective_action() == "finish" => break,
                Err(stop) if stop == "paused" || live_ctl.effective_action() == "pause" => {
                    timeline.persist(task_dir, playlist.target_duration)?;
                    return Err("paused".into());
                }
                Err(error) => {
                    if live {
                        let _ = timeline.persist(task_dir, playlist.target_duration);
                    }
                    return Err(error);
                }
            }
        }
    }
    match live_ctl.effective_action().as_str() {
        "cancel" => return Err("canceled".into()),
        "pause" => {
            if live {
                timeline.persist(task_dir, playlist.target_duration)?;
            }
            return Err("paused".into());
        }
        _ => {}
    }
    if live_ctl
        .finishing
        .is_some_and(|finishing| finishing.load(Ordering::SeqCst))
    {
        let _ = crate::task_control::set(control, "run")
            .or_else(|_| fs::write(control, "run").map_err(|error| error.to_string()));
    }
    let merge_control = live_ctl.merge_control();
    // A live audio rendition runs on its own playlist and starts at its own
    // edge; the program date-times of the first recorded segments line it up.
    let mut audio_offset = 0.0;
    if let Some(recorder) = live_audio.as_mut() {
        audio_merged = recorder.finish()?;
        if audio_merged.is_some() {
            let audio_start = LiveTimeline::load(&audio_dir).first_program_date;
            match timeline.first_program_date.zip(audio_start) {
                Some((video, audio)) => audio_offset = audio - video,
                None => eprintln!(
                    "HLS live audio has no EXT-X-PROGRAM-DATE-TIME; muxing without an offset"
                ),
            }
        }
    } else if live {
        // 续录后在初始播放列表加载前即触发“停止并保存”时，恢复此前已落盘的外部直播音轨。
        let saved_audio = LiveTimeline::load(&audio_dir);
        if !saved_audio.entries.is_empty() {
            let saved_audio_target = saved_audio
                .entries
                .iter()
                .map(|entry| entry.duration)
                .fold(1.0_f64, f64::max);
            write_timeline_playlist(&audio_dir, saved_audio_target, &saved_audio.entries, true)?;
            let output = audio_dir.join("merged.mp4");
            super::merge::merge_with_ffmpeg_opts(&audio_dir, &output, merge_control, false)?;
            audio_merged = Some(output);
            match timeline
                .first_program_date
                .zip(saved_audio.first_program_date)
            {
                Some((video, audio)) => audio_offset = audio - video,
                None => eprintln!(
                    "HLS live audio has no EXT-X-PROGRAM-DATE-TIME; muxing without an offset"
                ),
            }
        }
    }
    if timeline.entries.is_empty() {
        if live {
            return Err("未录制到任何直播分片".into());
        }
        return Err("no segments to concatenate".into());
    }
    if playlist.end_list || !live {
        vod.save(task_dir)?;
    }
    if live {
        timeline.persist(task_dir, playlist.target_duration)?;
    } else {
        validate_vod_ts(&timeline.entries, &mut vod, task_dir, merge_control)?;
    }
    write_timeline_playlist(task_dir, playlist.target_duration, &timeline.entries, true)?;
    if has_external_audio && !live {
        for item in &audio_prepared {
            audio_vod.remember(item.slot, &item.identity, file_len(&item.path));
        }
        audio_vod.save(&audio_dir)?;
        let entries = buffered_entries(&[], &audio_prepared, &HashSet::new(), false);
        validate_vod_ts(&entries, &mut audio_vod, &audio_dir, merge_control)?;
        write_timeline_playlist(&audio_dir, audio_target_duration, &entries, true)?;
        if let Some(progress) = &options.progress {
            crate::http_engine::write_media_merging(progress);
        }
        let output = audio_dir.join("merged.mp4");
        super::merge::merge_with_ffmpeg_opts(&audio_dir, &output, merge_control, false)?;
        audio_merged = Some(output);
    }
    let mut subtitles = Vec::new();
    // Sidecar cues are shifted to the output's zero: the first video segment's start.
    let media_start = timeline.entries.first().and_then(|entry| {
        super::start_time::media_start_ticks(&entry.path, entry.init_map_path.as_deref())
    });
    if live && options.download_subtitles {
        subtitles = live_subs.publish(task_dir, media_start);
    } else {
        let mut labels = BTreeSet::new();
        for track in subtitle_tracks {
            if let Some(uri) = &track.uri {
                let sub_dir = task_dir.join("subs");
                fs::create_dir_all(&sub_dir).map_err(|error| error.to_string())?;
                let label = unique_subtitle_label(&[&track.language, &track.name], &mut labels);
                let path = sub_dir.join(format!("{label}.vtt"));
                match download_vod_subtitle(uri, headers, proxy, &path, merge_control, media_start)
                {
                    Ok(()) => subtitles.push(path),
                    Err(error) if error == "paused" || error == "canceled" => return Err(error),
                    Err(error) => eprintln!("HLS subtitle download failed: {error}"),
                }
            }
        }
    }
    if let Some(progress) = options.progress.as_ref() {
        crate::http_engine::write_media_merging(progress);
    }
    let output = task_dir.join("merged.mp4");
    let files: Vec<PathBuf> = timeline
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    let can_concat = timeline.entries.iter().all(|entry| {
        entry.init_map_path.is_none()
            && !entry.discontinuity
            && extension(entry.path.to_string_lossy().as_ref()).eq_ignore_ascii_case("ts")
    });
    let needs_final_mux = audio_merged.is_some() || !subtitles.is_empty();
    if can_concat && needs_final_mux {
        let staged = task_dir.join(REMUX_STAGING_TS);
        concat_files(&files, &staged)?;
        let muxed = task_dir.join("muxed.mp4");
        let mux_result = mux_av_with_offset(
            &staged,
            audio_merged.as_deref(),
            &subtitles,
            &muxed,
            merge_control,
            audio_offset,
        );
        let _ = fs::remove_file(&staged);
        mux_result?;
        if let Some(audio) = &audio_merged {
            let _ = fs::remove_file(audio);
        }
        return Ok(muxed);
    }
    if can_concat && options.remux_ts_to_mp4 && super::merge::locate_ffmpeg().is_some() {
        // 可选：先拼接到 merged.ts，再无损重封装为 MP4；FFmpeg 失败时回落为原拼接结果。
        let staged = task_dir.join(REMUX_STAGING_TS);
        concat_files(&files, &staged)?;
        match super::merge::remux_ts_to_mp4_opts(&staged, &output, merge_control, !needs_final_mux)
        {
            Ok(()) => {
                let _ = fs::remove_file(&staged);
            }
            Err(error) if error == "paused" || error == "canceled" => {
                let _ = fs::remove_file(&staged);
                return Err(error);
            }
            Err(error) => {
                eprintln!("HLS TS→MP4 remux failed, keeping concatenated TS: {error}");
                if let Err(replace_error) = crate::atomic_replace::replace_file(&staged, &output) {
                    let _ = fs::remove_file(&staged);
                    return Err(replace_error.to_string());
                }
            }
        }
    } else if can_concat {
        concat_files(&files, &output)?;
    } else {
        let plain_ts = timeline.entries.iter().all(|entry| {
            entry.init_map_path.is_none()
                && extension(entry.path.to_string_lossy().as_ref()).eq_ignore_ascii_case("ts")
        });
        match super::merge::merge_with_ffmpeg_opts(
            task_dir,
            &output,
            merge_control,
            !needs_final_mux,
        ) {
            Ok(()) => {}
            Err(error) if error == "paused" || error == "canceled" || !plain_ts => {
                return Err(error)
            }
            Err(error) => {
                // 插播广告等不连续段可能改变分辨率，MP4 无法容纳时保留拼接后的 TS。
                eprintln!("HLS discontinuity merge failed, keeping concatenated TS: {error}");
                concat_files(&files, &output)?;
            }
        }
    }
    if needs_final_mux {
        let muxed = task_dir.join("muxed.mp4");
        let mux_result = mux_av_with_offset(
            &output,
            audio_merged.as_deref(),
            &subtitles,
            &muxed,
            merge_control,
            audio_offset,
        );
        let _ = fs::remove_file(&output);
        mux_result?;
        if let Some(audio) = &audio_merged {
            let _ = fs::remove_file(audio);
        }
        return Ok(muxed);
    }
    Ok(output)
}

fn sort_timeline(entries: &mut [TimelineEntry]) {
    entries.sort_by_key(|entry| (entry.media_sequence, entry.part_index.unwrap_or(u64::MAX)));
}

fn state_file(task_dir: &Path, leaf: &str) -> Option<PathBuf> {
    if playlist_leaf(Path::new(leaf)) != leaf {
        return None;
    }
    Some(task_dir.join("segments").join(leaf))
}

fn pending_segments(playlist: &Playlist, timeline: &[TimelineEntry]) -> Vec<Segment> {
    pending_segments_at(playlist, timeline, 0)
}

fn pending_live_segments(playlist: &Playlist, timeline: &LiveTimeline) -> Vec<Segment> {
    let mut pending = pending_segments_at(playlist, &timeline.entries, timeline.sequence_offset);
    if !timeline.skipped.is_empty() {
        pending.retain(|segment| {
            !timeline
                .skipped
                .contains(&live_segment_identity(segment, timeline.sequence_offset))
        });
    }
    pending
}

fn pending_segments_at(
    playlist: &Playlist,
    timeline: &[TimelineEntry],
    sequence_offset: u64,
) -> Vec<Segment> {
    let full_in_playlist: BTreeSet<u64> = playlist
        .segments
        .iter()
        .filter(|segment| segment.part_index.is_none())
        .map(|segment| sequence_offset.saturating_add(segment.media_sequence))
        .collect();
    let full_downloaded: BTreeSet<u64> = timeline
        .iter()
        .filter(|entry| entry.part_index.is_none())
        .map(|entry| entry.media_sequence)
        .collect();
    let identities: BTreeSet<&str> = timeline
        .iter()
        .map(|entry| entry.identity.as_str())
        .collect();
    let mut positions = BTreeSet::new();
    playlist
        .segments
        .iter()
        .filter(|segment| !segment.gap)
        .filter(|segment| {
            let eff_seq = sequence_offset.saturating_add(segment.media_sequence);
            !segment.is_part
                || !full_in_playlist.contains(&eff_seq) && !full_downloaded.contains(&eff_seq)
        })
        .filter(|segment| {
            !identities.contains(live_segment_identity(segment, sequence_offset).as_str())
        })
        .filter(|segment| {
            positions.insert((
                sequence_offset.saturating_add(segment.media_sequence),
                segment.part_index,
            ))
        })
        .cloned()
        .collect()
}

pub(super) fn load_playlist(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
) -> Result<Playlist, String> {
    let (status, body, final_url) =
        fetch_manifest_bytes(url, headers, proxy, true, super::MAX_MANIFEST_BYTES)
            .map_err(|error| error.to_string())?;
    if status != 200 && status != 206 {
        return Err(format!("HLS playlist HTTP {status}"));
    }
    let text = std::str::from_utf8(&body).map_err(|_| "HLS 文本不是 UTF-8")?;
    parse_playlist(text, &final_url)
}

// 只重试可恢复的网络失败；解密和写盘失败不应重新请求相同资源。
#[allow(clippy::too_many_arguments)]
fn download_segment(
    segment: &Segment,
    headers: &HashMap<String, String>,
    proxy: &str,
    path: &Path,
    control: &Path,
    key_bytes: Option<&Vec<u8>>,
    media_key: Option<&MediaKey>,
    sequence: u64,
    sync: bool,
    policy: RetryPolicy,
) -> Result<PathBuf, SegmentError> {
    let encryption = key_bytes
        .zip(media_key)
        .filter(|(_, key)| key.method.eq_ignore_ascii_case("AES-128"))
        .map(|(key, media_key)| {
            (
                key.as_slice(),
                media_key.iv.unwrap_or_else(|| sequence_iv(sequence)),
            )
        });
    let mut retry = policy.start();
    loop {
        match save_segment(
            &segment.uri,
            headers,
            proxy,
            path,
            control,
            segment.byterange,
            encryption,
            sync,
        ) {
            Ok(path) => return Ok(path),
            Err(error) => {
                let message = error.to_string();
                let skippable = policy.skips_exhausted_segments() && is_live_gap_error(&error);
                if !is_retryable_segment_error(&error) {
                    return Err(if skippable {
                        SegmentError::Skippable(message)
                    } else {
                        SegmentError::Fatal(message)
                    });
                }
                let Some(delay) = retry.next_delay() else {
                    let message = format!("{message}（已重试 {} 次）", retry.retries());
                    return Err(if skippable {
                        SegmentError::Skippable(message)
                    } else {
                        SegmentError::Fatal(message)
                    });
                };
                sleep_checked(delay, || check_live_control(control))?;
            }
        }
    }
}

fn file_len(path: &Path) -> u64 {
    path.metadata().map(|meta| meta.len()).unwrap_or(0)
}

fn sequence_iv(sequence: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

fn parse_iv(value: &str) -> Result<[u8; 16], String> {
    let mut hex = value
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .to_string();
    if hex.is_empty() || hex.len() > 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("无效 AES-128 IV: {value}"));
    }
    if !hex.len().is_multiple_of(2) {
        hex.insert(0, '0');
    }
    let padded = format!("{hex:0>32}");
    let mut iv = [0u8; 16];
    for (index, chunk) in padded.as_bytes().chunks(2).enumerate() {
        let text = std::str::from_utf8(chunk).map_err(|error| error.to_string())?;
        iv[index] = u8::from_str_radix(text, 16).map_err(|error| error.to_string())?;
    }
    Ok(iv)
}

pub(crate) fn resume_segment_path(
    seg_dir: &Path,
    index: usize,
    uri: &str,
) -> Option<std::path::PathBuf> {
    let path = seg_dir.join(format!("{:06}.{}", index, extension(uri)));
    (path.is_file() && path.metadata().map(|meta| meta.len() > 0).unwrap_or(false)).then_some(path)
}

fn extension(uri: &str) -> &str {
    Path::new(uri.split(['?', '#']).next().unwrap_or(uri))
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 12 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .unwrap_or("bin")
}

fn read_control(path: &Path) -> String {
    // 运行任务读进程内令牌，未注册路径仍读控制文件（行为不变）。
    crate::task_control::read_word(path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
