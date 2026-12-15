//! Live.

use super::*;

#[derive(Default)]
pub(super) struct LiveDashTrack {
    pub(super) files: Vec<PathBuf>,
    pub(super) durations: Vec<f64>,
    pub(super) seen: HashSet<(String, Option<ByteRange>)>,
    pub(super) init: Option<(String, Option<ByteRange>)>,
    pub(super) bytes: u64,
    pub(super) first_presentation_start: Option<f64>,
    pub(super) last_presentation_end: Option<f64>,
    pub(super) resumed_gap: bool,
    /// Segments given up on in this run; never persisted, so a resumed run may
    /// try them again while the window still lists them.
    pub(super) skipped: HashSet<(String, Option<ByteRange>)>,
    pub(super) consecutive_skips: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SavedLiveTrack {
    pub(super) files: Vec<String>,
    pub(super) durations: Vec<f64>,
    pub(super) seen: Vec<(String, Option<ByteRange>)>,
    pub(super) init: Option<(String, Option<ByteRange>)>,
    pub(super) bytes: u64,
    #[serde(default)]
    pub(super) first_presentation_start: Option<f64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SavedChoice {
    pub(super) id: String,
    pub(super) bandwidth: u64,
    pub(super) height: u32,
    pub(super) mime: String,
    pub(super) lang: String,
    pub(super) codecs: String,
    pub(super) content_type: String,
    pub(super) label: String,
    pub(super) period: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SavedSubtitleTrack {
    pub(super) id: String,
    pub(super) mime: String,
    pub(super) lang: String,
    pub(super) codecs: String,
    pub(super) content_type: String,
    pub(super) label: String,
    pub(super) init: Option<String>,
    pub(super) init_range: Option<ByteRange>,
    pub(super) media: Vec<String>,
    pub(super) media_ranges: Vec<Option<ByteRange>>,
    pub(super) media_durations: Vec<f64>,
    pub(super) period: usize,
}

impl From<&Representation> for SavedSubtitleTrack {
    fn from(rep: &Representation) -> Self {
        Self {
            id: rep.id.clone(),
            mime: rep.mime.clone(),
            lang: rep.lang.clone(),
            codecs: rep.codecs.clone(),
            content_type: rep.content_type.clone(),
            label: rep.label.clone(),
            init: rep.init.clone(),
            init_range: rep.init_range,
            media: rep.media.clone(),
            media_ranges: rep.media_ranges.clone(),
            media_durations: rep.media_durations.clone(),
            period: rep.period,
        }
    }
}

impl From<SavedSubtitleTrack> for Representation {
    fn from(saved: SavedSubtitleTrack) -> Self {
        Self {
            id: saved.id,
            mime: saved.mime,
            lang: saved.lang,
            codecs: saved.codecs,
            content_type: saved.content_type,
            label: saved.label,
            init: saved.init,
            init_range: saved.init_range,
            media: saved.media,
            media_ranges: saved.media_ranges,
            media_durations: saved.media_durations,
            period: saved.period,
            ..Default::default()
        }
    }
}

pub(super) fn live_dash_url_key(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    crate::media::identity::stable_media_url(trimmed)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct LiveDashState {
    pub(super) version: u32,
    pub(super) active: Option<DashPeriod>,
    #[serde(default)]
    pub(super) audio_active_period: Option<DashPeriod>,
    pub(super) first_period: Option<DashPeriod>,
    pub(super) cursors: Vec<LiveTrackCursor>,
    pub(super) primary_choice: Option<SavedChoice>,
    pub(super) audio_choice: Option<SavedChoice>,
    pub(super) primary: SavedLiveTrack,
    pub(super) audio: SavedLiveTrack,
    #[serde(default)]
    pub(super) subtitles: Vec<SavedSubtitleTrack>,
}

impl LiveDashTrack {
    pub(super) fn to_saved(&self) -> SavedLiveTrack {
        SavedLiveTrack {
            files: self
                .files
                .iter()
                .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
                .collect(),
            durations: self.durations.clone(),
            seen: self.seen.iter().cloned().collect(),
            init: self.init.clone(),
            bytes: self.bytes,
            first_presentation_start: self.first_presentation_start,
        }
    }

    pub(super) fn from_saved(saved: SavedLiveTrack, dir: &Path) -> Option<Self> {
        let mut files = Vec::with_capacity(saved.files.len());
        let mut bytes = 0u64;
        for name in &saved.files {
            if name.contains(['/', '\\']) || name.is_empty() {
                return None;
            }
            let path = dir.join(name);
            let meta = fs::metadata(&path).ok()?;
            if !meta.is_file() || meta.len() == 0 {
                return None;
            }
            bytes = bytes.saturating_add(meta.len());
            files.push(path);
        }
        let resumed_gap = !saved.durations.is_empty();
        Some(Self {
            files,
            durations: saved.durations,
            seen: saved
                .seen
                .into_iter()
                .map(|(url, range)| (live_dash_url_key(&url), range))
                .collect(),
            init: saved
                .init
                .map(|(url, range)| (live_dash_url_key(&url), range)),
            bytes,
            first_presentation_start: saved.first_presentation_start,
            last_presentation_end: None,
            resumed_gap,
            ..Self::default()
        })
    }
}

impl From<&Representation> for SavedChoice {
    fn from(rep: &Representation) -> Self {
        Self {
            id: rep.id.clone(),
            bandwidth: rep.bandwidth,
            height: rep.height,
            mime: rep.mime.clone(),
            lang: rep.lang.clone(),
            codecs: rep.codecs.clone(),
            content_type: rep.content_type.clone(),
            label: rep.label.clone(),
            period: rep.period,
        }
    }
}

impl From<SavedChoice> for Representation {
    fn from(saved: SavedChoice) -> Self {
        Self {
            id: saved.id,
            bandwidth: saved.bandwidth,
            height: saved.height,
            mime: saved.mime,
            lang: saved.lang,
            codecs: saved.codecs,
            content_type: saved.content_type,
            label: saved.label,
            period: saved.period,
            ..Default::default()
        }
    }
}

pub(super) const LIVE_DASH_STATE_VERSION: u32 = 1;

pub(super) fn live_dash_state_path(task_dir: &Path) -> PathBuf {
    task_dir.join("live_dash_state.json")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_live_dash_state(
    task_dir: &Path,
    active: &Option<DashPeriod>,
    audio_active_period: &Option<DashPeriod>,
    first_period: &Option<DashPeriod>,
    cursors: &[LiveTrackCursor],
    choices: &Option<(Representation, Option<Representation>)>,
    (primary, audio): (&LiveDashTrack, &LiveDashTrack),
    subtitles: &[Representation],
) -> Result<(), String> {
    let state = LiveDashState {
        version: LIVE_DASH_STATE_VERSION,
        active: active.clone(),
        audio_active_period: audio_active_period.clone(),
        first_period: first_period.clone(),
        cursors: cursors.to_vec(),
        primary_choice: choices.as_ref().map(|(v, _)| SavedChoice::from(v)),
        audio_choice: choices
            .as_ref()
            .and_then(|(_, a)| a.as_ref().map(SavedChoice::from)),
        primary: primary.to_saved(),
        audio: audio.to_saved(),
        subtitles: subtitles.iter().map(SavedSubtitleTrack::from).collect(),
    };
    let json = serde_json::to_string(&state).map_err(|error| error.to_string())?;
    let path = live_dash_state_path(task_dir);
    let tmp = task_dir.join(".live_dash_state.json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|error| error.to_string())?;
    crate::atomic_replace::replace_file(&tmp, &path).map_err(|error| error.to_string())
}

#[allow(clippy::type_complexity)]
pub(super) fn load_live_dash_state(
    task_dir: &Path,
    audio_dir: &Path,
) -> Option<(
    Option<DashPeriod>,
    Option<DashPeriod>,
    Option<DashPeriod>,
    Vec<LiveTrackCursor>,
    Option<(Representation, Option<Representation>)>,
    LiveDashTrack,
    LiveDashTrack,
    Vec<Representation>,
)> {
    let text = fs::read_to_string(live_dash_state_path(task_dir)).ok()?;
    let state: LiveDashState = serde_json::from_str(&text).ok()?;
    if state.version != LIVE_DASH_STATE_VERSION {
        return None;
    }
    let primary = LiveDashTrack::from_saved(state.primary, task_dir)?;
    let audio = LiveDashTrack::from_saved(state.audio, audio_dir)?;
    let audio_active = state.audio_active_period.or_else(|| {
        (!audio.durations.is_empty())
            .then(|| state.active.clone())
            .flatten()
    });
    let choices = state
        .primary_choice
        .map(|primary_choice| (primary_choice.into(), state.audio_choice.map(Into::into)));
    let subtitles = state.subtitles.into_iter().map(Into::into).collect();
    Some((
        state.active,
        audio_active,
        state.first_period,
        state.cursors,
        choices,
        primary,
        audio,
        subtitles,
    ))
}

impl LiveDashTrack {
    pub(super) fn new_media_start(&self, track: &Representation, next_period: bool) -> usize {
        if next_period {
            return 0;
        }
        track
            .media
            .iter()
            .enumerate()
            .rfind(|(index, url)| {
                self.seen
                    .contains(&(live_dash_url_key(url), track.media_ranges[*index]))
            })
            .map_or(0, |(index, _)| index + 1)
    }

    pub(super) fn has_new_media(&self, track: &Representation, next_period: bool) -> bool {
        self.new_media_start(track, next_period) < track.media.len()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn append(
        &mut self,
        track: &Representation,
        next_period: bool,
        kind: &str,
        dir: &Path,
        task_dir: &Path,
        headers: &HashMap<String, String>,
        proxy: &str,
        control: &Path,
        vod: &mut DashCheckpoint,
        checkpoint_scope: Option<&str>,
        other: &Self,
    ) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        self.last_presentation_end = None;
        let init_key = track
            .init
            .as_deref()
            .map(|url| (live_dash_url_key(url), track.init_range));
        let change_init = init_key != self.init;
        let init_only_unstarted = self.durations.is_empty()
            && !self.files.is_empty()
            && self.files.iter().all(|path| is_init_file(path));
        if init_only_unstarted && change_init {
            for path in self.files.drain(..) {
                if init_key.is_none() {
                    let _ = fs::remove_file(path);
                }
            }
            self.bytes = 0;
            self.seen.clear();
            self.init = None;
        }
        let initial = self.files.is_empty();
        if !initial && ((!next_period && change_init) || (change_init && init_key.is_none())) {
            return Err("直播 DASH 初始化段改变，无法安全接续当前轨道".into());
        }
        let mut pending_period_reset = next_period && !initial;
        let first_media = self.new_media_start(track, next_period || initial);
        let mut recording_started = !self.durations.is_empty();
        let checkpoint_id = checkpoint_scope.map(|scope| format!("{scope}:{}", track.id));
        let mut index = self.files.len();
        let mut push = |url: &str,
                        range,
                        name: String,
                        duration: Option<f64>,
                        retry: RetryPolicy|
         -> Result<(), SegmentError> {
            if read_control(control) != "run" {
                return Err(control_stop_error(control).into());
            }
            let path = resume_or_fetch(
                url,
                range,
                headers,
                proxy,
                &dir.join(&name),
                control,
                task_dir,
                kind,
                &name,
                checkpoint_id.as_deref().unwrap_or(&track.id),
                &track.mime,
                checkpoint_id.is_some(),
                vod,
                retry,
            )?;
            self.bytes = self
                .bytes
                .saturating_add(path.metadata().map_err(|error| error.to_string())?.len());
            self.files.push(path);
            if let Some(duration) = duration {
                self.durations.push(duration);
            }
            crate::http_engine::write_media_progress(
                &task_dir.join("progress.json"),
                self.bytes.saturating_add(other.bytes),
                (self.files.len() + other.files.len()) as u64,
                0,
                true,
            );
            Ok(())
        };

        if change_init {
            if let Some(url) = &track.init {
                match read_control(control).as_str() {
                    "run" => {}
                    "finish" => return Ok(()),
                    _ => return Err(control_stop_error(control)),
                }
                let (name, duration) = if initial {
                    ("init.mp4".into(), None)
                } else {
                    (format!("seg-{index:04}-init.mp4"), Some(0.0))
                };
                let retry = RetryPolicy::live_segment(
                    track.media_durations.first().copied().unwrap_or(0.0),
                );
                if let Err(error) = push(url, track.init_range, name, duration, retry) {
                    // An initialization segment cannot be skipped.
                    let error = String::from(error);
                    if error == "finish" {
                        return Ok(());
                    }
                    return Err(error);
                }
                if pending_period_reset {
                    self.seen.clear();
                    pending_period_reset = false;
                }
                index += 1;
            }
            self.init = init_key;
        }
        let mut boundary = ((next_period && !initial) || self.resumed_gap) && !change_init;
        self.resumed_gap = false;
        for (media_index, url) in track.media.iter().enumerate().skip(first_media) {
            match read_control(control).as_str() {
                "run" => {}
                "finish" => break,
                _ => return Err(control_stop_error(control)),
            }
            let range = track.media_ranges[media_index];
            let seen_key = (live_dash_url_key(url), range);
            if !pending_period_reset
                && (self.seen.contains(&seen_key) || self.skipped.contains(&seen_key))
            {
                continue;
            }
            let name = if boundary {
                format!("seg-{index:04}-period.m4s")
            } else {
                format!("seg-{index:04}.m4s")
            };
            let duration = track
                .media_durations
                .get(media_index)
                .copied()
                .unwrap_or(0.0);
            match push(
                url,
                range,
                name,
                Some(duration),
                RetryPolicy::live_segment(duration),
            ) {
                Ok(()) => self.consecutive_skips = 0,
                Err(SegmentError::Skippable(error)) => {
                    self.consecutive_skips += 1;
                    eprintln!(
                        "DASH live {kind} segment {media_index} skipped after retries, recording continues with a gap: {error}"
                    );
                    if self.consecutive_skips > MAX_CONSECUTIVE_SKIPS {
                        return Err(format!(
                            "直播连续 {} 个分片无法下载：{error}",
                            self.consecutive_skips
                        ));
                    }
                    self.skipped.insert(seen_key);
                    // The next landed segment starts after a gap.
                    boundary = true;
                    continue;
                }
                Err(SegmentError::Fatal(error)) => {
                    if error == "finish" {
                        break;
                    }
                    return Err(error);
                }
            }
            if pending_period_reset {
                self.seen.clear();
                pending_period_reset = false;
            }
            self.seen.insert(seen_key);
            let seg_start = track
                .media_presentation_starts
                .get(media_index)
                .copied()
                .or_else(|| {
                    track
                        .live_end
                        .zip(track.media_durations.get(media_index..))
                        .map(|(end, durations)| end - durations.iter().sum::<f64>())
                });
            if !recording_started {
                self.first_presentation_start = seg_start;
                recording_started = true;
            }
            self.last_presentation_end = seg_start.map(|start| start + duration);
            index += 1;
            boundary = false;
        }
        Ok(())
    }

    pub(super) fn write_playlist(&self, dir: &Path) -> Result<(), String> {
        if !write_dash_preview_track(&dir.join("local.m3u8"), &self.files, &self.durations, true)? {
            write_dash_playlist(dir, &self.files)?;
        }
        Ok(())
    }
}

pub(super) fn live_av_offset(video: &LiveDashTrack, audio: &LiveDashTrack) -> f64 {
    video
        .first_presentation_start
        .zip(audio.first_presentation_start)
        .map_or(0.0, |(video, audio)| audio - video)
}

pub(super) fn live_period_begin(
    periods: &[DashPeriod],
    active: Option<&DashPeriod>,
) -> Result<usize, String> {
    // DASH-IF: MPD refreshes may remove expired Periods. Their list indices
    // can change, so follow Period@id (or an explicit start if the ID is absent).
    let mut ids = HashSet::new();
    let mut previous_start = None;
    for period in periods {
        if let Some(id) = &period.id {
            if !ids.insert(id) {
                return Err("直播 DASH 清单包含重复的 Period ID".into());
            }
        } else if periods.len() > 1 && period.start.is_none() {
            return Err("直播 DASH 有多个 Period，但缺少可用于跟踪的 ID 或开始时间".into());
        }
        if let Some(start) = period.start {
            if previous_start.is_some_and(|previous| previous >= start) {
                return Err("直播 DASH 清单的 Period 开始时间未按顺序排列".into());
            }
            previous_start = Some(start);
        }
    }
    let Some(active) = active else {
        return Ok(0);
    };
    if let Some(index) = periods.iter().position(|period| period.same_as(active)) {
        return Ok(index);
    }
    if let Some(start) = active.start {
        if periods.iter().all(|period| period.start.is_some()) {
            return Ok(periods
                .iter()
                .position(|period| {
                    period
                        .start
                        .is_some_and(|period_start| period_start > start)
                })
                .unwrap_or(periods.len()));
        }
    }
    Err("直播 DASH 更换了 Period，无法确定新旧时间轴顺序".into())
}

pub(super) fn continuing_live_track<'a>(
    representations: &'a [Representation],
    index: usize,
    selected: &Representation,
    same_period: bool,
    preferred_variant_id: &str,
) -> Result<&'a Representation, String> {
    let part = if same_period {
        representations.iter().find(|item| {
            item.period == index
                && item.id == selected.id
                && track_kind(item) == track_kind(selected)
        })
    } else {
        match_period_track(representations, index, selected, preferred_variant_id)
    }
    .ok_or("直播 DASH 的新清单缺少选定音视频轨道")?;
    if !part.mime.eq_ignore_ascii_case(&selected.mime)
        || (!selected.lang.is_empty() && !part.lang.eq_ignore_ascii_case(&selected.lang))
        || (!part.codecs.is_empty()
            && !selected.codecs.is_empty()
            && codec_family(&part.codecs) != codec_family(&selected.codecs))
    {
        return Err("直播 DASH 轨道格式变化，无法无损拼接".into());
    }
    Ok(part)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct LiveTrackCursor {
    pub(super) period: DashPeriod,
    pub(super) id: String,
    pub(super) mime: String,
    pub(super) end: Option<f64>,
    #[serde(default)]
    pub(super) kind: Option<u8>,
}

impl LiveTrackCursor {
    pub(super) fn matches(&self, period: &DashPeriod, id: &str, mime: &str) -> bool {
        self.period.same_as(period) && self.id == id && self.mime.eq_ignore_ascii_case(mime)
    }

    pub(super) fn effective_kind(&self) -> u8 {
        self.kind.unwrap_or_else(|| {
            track_kind(&Representation {
                id: self.id.clone(),
                mime: self.mime.clone(),
                ..Default::default()
            })
        })
    }
}

pub(super) fn remember_live_cursor(
    cursors: &mut Vec<LiveTrackCursor>,
    period: &DashPeriod,
    track: &Representation,
) {
    remember_live_cursor_until(cursors, period, track, track.live_end);
}

pub(super) fn remember_live_cursor_until(
    cursors: &mut Vec<LiveTrackCursor>,
    period: &DashPeriod,
    track: &Representation,
    recorded_end: Option<f64>,
) {
    let kind = track_kind(track);
    cursors.retain(|cursor| {
        cursor.period.same_as(period)
            || (cursor.effective_kind() != kind
                && !(cursor.id == track.id && cursor.mime.eq_ignore_ascii_case(&track.mime)))
    });
    if let Some(cursor) = cursors
        .iter_mut()
        .find(|cursor| cursor.matches(period, &track.id, &track.mime))
    {
        cursor.kind = Some(kind);
        if let Some(end) = recorded_end {
            cursor.end = Some(cursor.end.map_or(end, |old| old.max(end)));
        }
    } else {
        cursors.push(LiveTrackCursor {
            period: period.clone(),
            id: track.id.clone(),
            mime: track.mime.clone(),
            end: recorded_end,
            kind: Some(kind),
        });
    }
}

pub(super) fn strip_representation_media(rep: &Representation) -> Representation {
    let mut meta = rep.clone();
    meta.media.clear();
    meta.media_ranges.clear();
    meta.media_durations.clear();
    meta.media_presentation_starts.clear();
    meta
}

#[allow(clippy::too_many_arguments)]
pub(super) fn download_live_dash(
    mut manifest: DashManifest,
    mut xml: String,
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
    vod: &mut DashCheckpoint,
) -> Result<PathBuf, String> {
    let audio_dir = task_dir.join("audio");
    let (
        mut primary_active,
        mut audio_active,
        mut first_period,
        mut cursors,
        mut choices,
        mut primary,
        mut audio,
        mut subtitles,
    ) = load_live_dash_state(task_dir, &audio_dir).unwrap_or_else(|| {
        (
            None,
            None,
            None,
            Vec::new(),
            None,
            LiveDashTrack::default(),
            LiveDashTrack::default(),
            Vec::new(),
        )
    });
    let clock_offset = manifest.clock_offset;
    if !cursors.is_empty() {
        if let Ok(mut anchored) = parse_mpd_for_recording(
            &xml,
            &manifest.document_url,
            local_clock()? + clock_offset,
            crate::media::MAX_EXPANDED_MEDIA_BYTES,
            &cursors,
        ) {
            anchored.clock_offset = clock_offset;
            manifest = anchored;
        }
    }

    loop {
        match read_control(control).as_str() {
            "cancel" => return Err("canceled".into()),
            "pause" => {
                let _ = save_live_dash_state(
                    task_dir,
                    &primary_active,
                    &audio_active,
                    &first_period,
                    &cursors,
                    &choices,
                    (&primary, &audio),
                    &subtitles,
                );
                return Err("paused".into());
            }
            "finish" => break,
            _ => {}
        }
        let primary_start = live_period_begin(&manifest.periods, primary_active.as_ref())?;
        let has_secondary = choices.as_ref().is_some_and(|(_, sec)| sec.is_some());
        let audio_start = if has_secondary {
            live_period_begin(&manifest.periods, audio_active.as_ref())?
        } else {
            primary_start
        };
        let start = primary_start.min(audio_start);
        let mut _saw_future_period = false;
        let mut audio_blocked = false;
        for (index, period) in manifest.periods.iter().enumerate().skip(start) {
            match read_control(control).as_str() {
                "cancel" => return Err("canceled".into()),
                "pause" => {
                    let _ = save_live_dash_state(
                        task_dir,
                        &primary_active,
                        &audio_active,
                        &first_period,
                        &cursors,
                        &choices,
                        (&primary, &audio),
                        &subtitles,
                    );
                    return Err("paused".into());
                }
                "finish" => break,
                _ => {}
            }
            let primary_same_period = primary_active
                .as_ref()
                .is_some_and(|old| period.same_as(old));
            let audio_same_period = audio_active.as_ref().is_some_and(|old| period.same_as(old));
            if manifest.expired_periods.contains(&index)
                || (manifest.before_start_window_periods.contains(&index)
                    && !primary_same_period
                    && !audio_same_period)
            {
                continue;
            }
            let current_has_secondary = choices.as_ref().is_some_and(|(_, sec)| sec.is_some());
            let do_primary = index >= primary_start;
            let do_audio = !audio_blocked
                && (choices.is_none() || (current_has_secondary && index >= audio_start));
            if !do_primary && !do_audio {
                break;
            }
            if do_primary {
                if let (Some(old_start), Some(new_start)) = (
                    primary_active.as_ref().and_then(|old| old.start),
                    period.start,
                ) {
                    if (primary_same_period && new_start != old_start)
                        || (!primary_same_period && new_start <= old_start)
                    {
                        return Err("直播 DASH 的 Period 开始时间不连续".into());
                    }
                }
            }
            if do_audio {
                if let (Some(old_start), Some(new_start)) = (
                    audio_active.as_ref().and_then(|old| old.start),
                    period.start,
                ) {
                    if (audio_same_period && new_start != old_start)
                        || (!audio_same_period && new_start <= old_start)
                    {
                        return Err("直播 DASH 的 Period 开始时间不连续".into());
                    }
                }
            }
            let (mut track, mut secondary) =
                if let Some((chosen_primary, chosen_secondary)) = &choices {
                    let track = if do_primary {
                        Some(
                            continuing_live_track(
                                &manifest.representations,
                                index,
                                chosen_primary,
                                primary_same_period,
                                preferred_variant_id,
                            )?
                            .clone(),
                        )
                    } else {
                        None
                    };
                    let secondary = if do_audio {
                        chosen_secondary
                            .as_ref()
                            .map(|item| {
                                continuing_live_track(
                                    &manifest.representations,
                                    index,
                                    item,
                                    audio_same_period,
                                    "",
                                )
                            })
                            .transpose()?
                            .cloned()
                    } else {
                        None
                    };
                    (track, secondary)
                } else {
                    let candidates: Vec<_> = manifest
                        .representations
                        .iter()
                        .filter(|item| item.period == index)
                        .cloned()
                        .collect();
                    let video = select_video(
                        &candidates,
                        preferred_bandwidth,
                        preferred_height,
                        preferred_variant_id,
                    );
                    let music = select_audio(&candidates, preferred_audio);
                    let Some(track) = video.or(music) else {
                        continue;
                    };
                    (
                        Some(track.clone()),
                        music.filter(|_| video.is_some()).cloned(),
                    )
                };
            if let Some(track) = &mut track {
                if let Err(error) = expand_segment_base(track, headers, proxy, control) {
                    if error == "finish" || read_control(control) == "finish" {
                        break;
                    }
                    if read_control(control) == "cancel" || error == "canceled" {
                        return Err("canceled".into());
                    }
                    if error == "paused" || read_control(control) == "pause" {
                        let _ = save_live_dash_state(
                            task_dir,
                            &primary_active,
                            &audio_active,
                            &first_period,
                            &cursors,
                            &choices,
                            (&primary, &audio),
                            &subtitles,
                        );
                        return Err("paused".into());
                    }
                    if !primary.files.is_empty() || !audio.files.is_empty() || !subtitles.is_empty()
                    {
                        let _ = save_live_dash_state(
                            task_dir,
                            &primary_active,
                            &audio_active,
                            &first_period,
                            &cursors,
                            &choices,
                            (&primary, &audio),
                            &subtitles,
                        );
                    }
                    return Err(error);
                }
            }
            if let Some(secondary) = &mut secondary {
                if let Err(error) = expand_segment_base(secondary, headers, proxy, control) {
                    if error == "finish" || read_control(control) == "finish" {
                        break;
                    }
                    if read_control(control) == "cancel" || error == "canceled" {
                        return Err("canceled".into());
                    }
                    if error == "paused" || read_control(control) == "pause" {
                        let _ = save_live_dash_state(
                            task_dir,
                            &primary_active,
                            &audio_active,
                            &first_period,
                            &cursors,
                            &choices,
                            (&primary, &audio),
                            &subtitles,
                        );
                        return Err("paused".into());
                    }
                    if !primary.files.is_empty() || !audio.files.is_empty() || !subtitles.is_empty()
                    {
                        let _ = save_live_dash_state(
                            task_dir,
                            &primary_active,
                            &audio_active,
                            &first_period,
                            &cursors,
                            &choices,
                            (&primary, &audio),
                            &subtitles,
                        );
                    }
                    return Err(error);
                }
            }
            if track.as_ref().is_some_and(|t| t.whole_file)
                || secondary.as_ref().is_some_and(|item| item.whole_file)
            {
                return Err("直播 DASH 无法使用没有分片索引的整文件轨道".into());
            }
            if do_primary && !primary_same_period {
                let primary_empty = track.as_ref().is_none_or(|t| t.media.is_empty());
                if primary_empty {
                    if primary_active.is_none() {
                        let later_has_segments =
                            ((index + 1)..manifest.periods.len()).any(|later| {
                                !manifest.expired_periods.contains(&later)
                                    && !manifest.before_start_window_periods.contains(&later)
                                    && manifest.representations.iter().any(|rep| {
                                        rep.period == later
                                            && (!rep.media.is_empty() || rep.index_range.is_some())
                                    })
                            });
                        if later_has_segments {
                            continue;
                        }
                    }
                    _saw_future_period = true;
                    break;
                }
                if primary_active.is_none()
                    && secondary.as_ref().is_some_and(|item| item.media.is_empty())
                {
                    _saw_future_period = true;
                    break;
                }
            }
            if choices.is_none() {
                if let Some(track_ref) = &track {
                    choices = Some((
                        strip_representation_media(track_ref),
                        secondary.as_ref().map(strip_representation_media),
                    ));
                }
            }
            let mut appended_any = false;
            if let Some(track_ref) = &track {
                let primary_next_period = primary_active.is_some() && !primary_same_period;
                let kind = if is_video(track_ref) {
                    "video"
                } else {
                    "audio"
                };
                if primary.has_new_media(track_ref, primary_next_period) {
                    let prev_len = primary.durations.len();
                    let prev_files = primary.files.len();
                    let append_res = primary.append(
                        track_ref,
                        primary_next_period,
                        kind,
                        task_dir,
                        task_dir,
                        headers,
                        proxy,
                        control,
                        vod,
                        None,
                        &audio,
                    );
                    if primary.durations.len() > prev_len {
                        primary_active = Some(period.clone());
                        first_period.get_or_insert_with(|| period.clone());
                        if let Some((ref mut saved_primary, _)) = choices {
                            *saved_primary = strip_representation_media(track_ref);
                        }
                        remember_live_cursor_until(
                            &mut cursors,
                            period,
                            track_ref,
                            primary.last_presentation_end,
                        );
                        appended_any = true;
                    } else if primary.files.len() > prev_files {
                        appended_any = true;
                    }
                    if let Err(error) = append_res {
                        if error == "finish" {
                            if primary.durations.len() == prev_len && primary_same_period {
                                remember_live_cursor_until(
                                    &mut cursors,
                                    period,
                                    track_ref,
                                    primary.last_presentation_end,
                                );
                            }
                            break;
                        }
                        if read_control(control) == "cancel" || error == "canceled" {
                            return Err("canceled".into());
                        }
                        if error == "paused" || read_control(control) == "pause" {
                            let _ = save_live_dash_state(
                                task_dir,
                                &primary_active,
                                &audio_active,
                                &first_period,
                                &cursors,
                                &choices,
                                (&primary, &audio),
                                &subtitles,
                            );
                            return Err("paused".into());
                        }
                        if read_control(control) == "finish" {
                            break;
                        }
                        if appended_any
                            || !primary.files.is_empty()
                            || !audio.files.is_empty()
                            || !subtitles.is_empty()
                        {
                            let _ = save_live_dash_state(
                                task_dir,
                                &primary_active,
                                &audio_active,
                                &first_period,
                                &cursors,
                                &choices,
                                (&primary, &audio),
                                &subtitles,
                            );
                        }
                        return Err(error);
                    }
                    remember_live_cursor(&mut cursors, period, track_ref);
                    appended_any = true;
                }
                if !primary_same_period {
                    primary_active = Some(period.clone());
                    first_period.get_or_insert_with(|| period.clone());
                    if let Some((ref mut saved_primary, _)) = choices {
                        *saved_primary = strip_representation_media(track_ref);
                    }
                }
            }
            if let Some(item) = &secondary {
                if !audio_same_period && item.media.is_empty() {
                    audio_blocked = true;
                } else {
                    let audio_next_period = audio_active.is_some() && !audio_same_period;
                    if audio.has_new_media(item, audio_next_period) {
                        let scope = period
                            .id
                            .clone()
                            .or_else(|| period.start.map(|time| time.to_string()));
                        let prev_len = audio.durations.len();
                        let prev_files = audio.files.len();
                        let append_res = audio.append(
                            item,
                            audio_next_period,
                            "audio",
                            &audio_dir,
                            task_dir,
                            headers,
                            proxy,
                            control,
                            vod,
                            Some(scope.as_deref().unwrap_or("implicit")),
                            &primary,
                        );
                        if audio.durations.len() > prev_len {
                            audio_active = Some(period.clone());
                            if let Some((_, ref mut saved_secondary)) = choices {
                                *saved_secondary = Some(strip_representation_media(item));
                            }
                            remember_live_cursor_until(
                                &mut cursors,
                                period,
                                item,
                                audio.last_presentation_end,
                            );
                            appended_any = true;
                        } else if audio.files.len() > prev_files {
                            appended_any = true;
                        }
                        if let Err(error) = append_res {
                            if error == "finish" {
                                if audio.durations.len() == prev_len && audio_same_period {
                                    remember_live_cursor_until(
                                        &mut cursors,
                                        period,
                                        item,
                                        audio.last_presentation_end,
                                    );
                                }
                                break;
                            }
                            if read_control(control) == "cancel" || error == "canceled" {
                                return Err("canceled".into());
                            }
                            if error == "paused" || read_control(control) == "pause" {
                                let _ = save_live_dash_state(
                                    task_dir,
                                    &primary_active,
                                    &audio_active,
                                    &first_period,
                                    &cursors,
                                    &choices,
                                    (&primary, &audio),
                                    &subtitles,
                                );
                                return Err("paused".into());
                            }
                            if read_control(control) == "finish" {
                                break;
                            }
                            if appended_any
                                || !primary.files.is_empty()
                                || !audio.files.is_empty()
                                || !subtitles.is_empty()
                            {
                                let _ = save_live_dash_state(
                                    task_dir,
                                    &primary_active,
                                    &audio_active,
                                    &first_period,
                                    &cursors,
                                    &choices,
                                    (&primary, &audio),
                                    &subtitles,
                                );
                            }
                            return Err(error);
                        }
                        remember_live_cursor(&mut cursors, period, item);
                        appended_any = true;
                    }
                    if !audio_same_period && !item.media.is_empty() {
                        audio_active = Some(period.clone());
                        if let Some((_, ref mut saved_secondary)) = choices {
                            *saved_secondary = Some(strip_representation_media(item));
                        }
                    }
                }
            }
            cursors.retain(|cursor| {
                primary_active
                    .as_ref()
                    .is_some_and(|p| cursor.period.same_as(p))
                    || audio_active
                        .as_ref()
                        .is_some_and(|p| cursor.period.same_as(p))
            });
            let is_first_period =
                period.same_as(first_period.get_or_insert_with(|| period.clone()));
            let mut subtitles_changed = false;
            // Sidecars currently keep their original timeline. Do not append
            // later Periods' cues without rebasing their timestamps.
            if download_subtitles && is_first_period {
                let tracks: Vec<_> = manifest
                    .representations
                    .iter()
                    .filter(|item| item.period == index)
                    .cloned()
                    .collect();
                for mut item in select_subtitles(&tracks) {
                    if expand_segment_base(&mut item, headers, proxy, control).is_ok() {
                        subtitles_changed |= merge_sub_track(&mut subtitles, &item);
                    }
                }
                if subtitles_changed {
                    save_dash_subtitles(task_dir, &subtitles, headers, proxy, control, vod);
                }
            }
            if appended_any || subtitles_changed {
                let _ = save_live_dash_state(
                    task_dir,
                    &primary_active,
                    &audio_active,
                    &first_period,
                    &cursors,
                    &choices,
                    (&primary, &audio),
                    &subtitles,
                );
            }
        }
        match read_control(control).as_str() {
            "cancel" => return Err("canceled".into()),
            "pause" => {
                let _ = save_live_dash_state(
                    task_dir,
                    &primary_active,
                    &audio_active,
                    &first_period,
                    &cursors,
                    &choices,
                    (&primary, &audio),
                    &subtitles,
                );
                return Err("paused".into());
            }
            "finish" => break,
            _ => {}
        }
        if !manifest.dynamic {
            break;
        }
        let wait = minimum_update_period(&xml).unwrap_or(3.0).clamp(0.4, 8.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(wait);
        let mut finish_requested = false;
        loop {
            match read_control(control).as_str() {
                "run" => {}
                "cancel" => return Err("canceled".into()),
                "pause" => {
                    let _ = save_live_dash_state(
                        task_dir,
                        &primary_active,
                        &audio_active,
                        &first_period,
                        &cursors,
                        &choices,
                        (&primary, &audio),
                        &subtitles,
                    );
                    return Err("paused".into());
                }
                "finish" => {
                    finish_requested = true;
                    break;
                }
                _ => break,
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(100)));
        }
        if finish_requested {
            break;
        }
        match read_control(control).as_str() {
            "run" => {}
            "cancel" => return Err("canceled".into()),
            "pause" => {
                let _ = save_live_dash_state(
                    task_dir,
                    &primary_active,
                    &audio_active,
                    &first_period,
                    &cursors,
                    &choices,
                    (&primary, &audio),
                    &subtitles,
                );
                return Err("paused".into());
            }
            "finish" => break,
            _ => return Err(control_stop_error(control)),
        }
        let refreshed = match refresh_live_manifest(
            url,
            headers,
            proxy,
            control,
            RetryPolicy::live_manifest(minimum_update_period(&xml).unwrap_or(3.0)),
        ) {
            Ok(Some(pair)) => pair,
            Ok(None) => break,
            Err(error) => {
                if error == "finish" || read_control(control) == "finish" {
                    break;
                }
                if read_control(control) == "cancel" || error == "canceled" {
                    return Err("canceled".into());
                }
                if error == "paused" || read_control(control) == "pause" {
                    let _ = save_live_dash_state(
                        task_dir,
                        &primary_active,
                        &audio_active,
                        &first_period,
                        &cursors,
                        &choices,
                        (&primary, &audio),
                        &subtitles,
                    );
                    return Err("paused".into());
                }
                if !primary.files.is_empty() || !audio.files.is_empty() || !subtitles.is_empty() {
                    let _ = save_live_dash_state(
                        task_dir,
                        &primary_active,
                        &audio_active,
                        &first_period,
                        &cursors,
                        &choices,
                        (&primary, &audio),
                        &subtitles,
                    );
                }
                return Err(error);
            }
        };
        let (body, final_url) = refreshed;
        xml = String::from_utf8(body).map_err(|_| "DASH 清单不是 UTF-8")?;
        manifest = parse_mpd_for_recording(
            &xml,
            &final_url,
            local_clock()? + clock_offset,
            crate::media::MAX_EXPANDED_MEDIA_BYTES,
            &cursors,
        )?;
        manifest.clock_offset = clock_offset;
    }
    if primary.durations.is_empty() {
        return Err("DASH representation produced no segments".into());
    }
    primary.write_playlist(task_dir)?;
    let merged_audio = if audio.durations.is_empty() {
        None
    } else {
        audio.write_playlist(&audio_dir)?;
        crate::http_engine::write_media_merging(&task_dir.join("progress.json"));
        let output = audio_dir.join("merged.m4a");
        crate::media::merge::merge_with_ffmpeg_opts(&audio_dir, &output, control, false)?;
        Some(output)
    };
    finish_dash(
        task_dir,
        false,
        merged_audio.map(|path| (path, live_av_offset(&primary, &audio))),
        subtitles,
        headers,
        proxy,
        control,
        vod,
    )
}

pub(super) fn refresh_live_manifest(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    policy: RetryPolicy,
) -> Result<Option<(Vec<u8>, String)>, String> {
    let mut throttle = crate::net_policy::current_throttle_context().unwrap_or_default();
    if throttle.control.as_os_str().is_empty() && !control.as_os_str().is_empty() {
        throttle.control = control.to_path_buf();
    }
    crate::net_policy::with_throttle_context(Some(throttle), || {
        let mut retry = policy.start();
        loop {
            match read_control(control).as_str() {
                "run" => {}
                "finish" => return Ok(None),
                _ => return Err(control_stop_error(control)),
            }
            let error = match fetch_manifest_bytes(
                url,
                headers,
                proxy,
                false,
                crate::media::MAX_MANIFEST_BYTES,
            ) {
                Ok((status, body, final_url)) if status == 200 || status == 206 => {
                    return Ok(Some((body, final_url)));
                }
                Ok((status, _, _)) => {
                    let error = format!(
                        "DASH live manifest HTTP {status} after {} attempt(s)",
                        retry.retries() + 1
                    );
                    if !matches!(status, 408 | 425 | 429 | 500..=599) {
                        return Err(error);
                    }
                    error
                }
                Err(error) => {
                    match read_control(control).as_str() {
                        "finish" => return Ok(None),
                        "run" => {}
                        _ => return Err(control_stop_error(control)),
                    }
                    if matches!(
                        error,
                        crate::http_engine::EngineError::Pause
                            | crate::http_engine::EngineError::Cancel
                    ) {
                        return Err(control_stop_error(control));
                    }
                    let message = error.to_string();
                    if !crate::media::transfer::is_retryable_live_manifest_error(&message) {
                        return Err(message);
                    }
                    message
                }
            };
            let Some(delay) = retry.next_delay() else {
                return Err(error);
            };
            let waited = sleep_checked(delay, || match read_control(control).as_str() {
                "run" => Ok(()),
                "finish" => Err(None),
                _ => Err(Some(control_stop_error(control))),
            });
            match waited {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(stop)) => return Err(stop),
            }
        }
    })
}
