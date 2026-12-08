//! Timeline.

use super::*;

impl LiveTimeline {
    pub(super) fn load(task_dir: &Path) -> Self {
        let path = task_dir.join("live_state.json");
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Self::default();
        };
        if value.get("version").and_then(|item| item.as_u64()) != Some(2) {
            return Self::default();
        }
        let sequence_offset = value
            .get("sequence_offset")
            .and_then(|item| item.as_u64())
            .unwrap_or(0);
        let pending_epoch_discontinuity = value
            .get("pending_epoch_discontinuity")
            .and_then(|item| item.as_bool())
            .unwrap_or(false);
        let first_program_date = value
            .get("first_program_date")
            .and_then(|item| item.as_f64());
        let mut entries = Vec::new();
        let Some(items) = value.get("segments").and_then(|item| item.as_array()) else {
            return Self::default();
        };
        for item in items {
            let identity = item
                .get("identity")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            let uri = item
                .get("uri")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            let Some(media_sequence) = item.get("media_sequence").and_then(|value| value.as_u64())
            else {
                continue;
            };
            let Some(path) = item
                .get("path")
                .and_then(|value| value.as_str())
                .and_then(|leaf| state_file(task_dir, leaf))
            else {
                continue;
            };
            if identity.is_empty() || file_len(&path) == 0 {
                continue;
            }
            let init_map_path = item
                .get("init_map_path")
                .and_then(|value| value.as_str())
                .and_then(|leaf| state_file(task_dir, leaf))
                .filter(|path| file_len(path) > 0);
            entries.push(TimelineEntry {
                identity,
                uri,
                media_sequence,
                part_index: item.get("part_index").and_then(|value| value.as_u64()),
                path,
                duration: item
                    .get("duration")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.0)
                    .max(0.0),
                discontinuity: item
                    .get("discontinuity")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
                init_map_path,
            });
        }
        sort_timeline(&mut entries);
        let next_slot = entries
            .iter()
            .filter_map(|entry| {
                entry
                    .path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .max()
            .map(|slot| slot.saturating_add(1))
            .unwrap_or(0);
        Self {
            entries,
            next_slot,
            sequence_offset,
            pending_epoch_discontinuity,
            first_program_date,
            ..Self::default()
        }
    }

    pub(super) fn effective_sequence(&self, raw_sequence: u64) -> u64 {
        self.sequence_offset.saturating_add(raw_sequence)
    }

    pub(super) fn observe_playlist(&mut self, playlist: &Playlist) {
        let non_gap: Vec<&Segment> = playlist
            .segments
            .iter()
            .filter(|segment| !segment.gap)
            .collect();
        if self.entries.is_empty() || non_gap.is_empty() {
            return;
        }
        let offset = self.sequence_offset;
        let any_matches = non_gap.iter().any(|segment| {
            let cand_seq = self.effective_sequence(segment.media_sequence);
            let stable = stable_media_url(&segment.uri);
            let cand_id = live_segment_identity(segment, offset);
            self.entries.iter().any(|entry| {
                entry.media_sequence == cand_seq
                    && entry.part_index == segment.part_index
                    && (entry.identity == cand_id || (!entry.uri.is_empty() && entry.uri == stable))
            })
        });
        if any_matches {
            return;
        }
        let max_timeline_seq = self
            .entries
            .iter()
            .map(|entry| entry.media_sequence)
            .max()
            .unwrap_or(0);
        let min_cand = non_gap
            .iter()
            .map(|segment| self.effective_sequence(segment.media_sequence))
            .min()
            .unwrap_or(0);
        let conflicting_slot = non_gap.iter().any(|segment| {
            let cand_seq = self.effective_sequence(segment.media_sequence);
            self.entries.iter().any(|entry| {
                entry.media_sequence == cand_seq && entry.part_index == segment.part_index
            })
        });
        if min_cand < max_timeline_seq || conflicting_slot {
            self.sequence_offset = max_timeline_seq.saturating_add(1);
            self.pending_epoch_discontinuity = true;
        } else if min_cand > max_timeline_seq.saturating_add(1) {
            // The window slid past segments that were never fetched (a stall or
            // a slow reload): they are gone, so the next segment starts after a gap.
            eprintln!(
                "HLS live window moved past segments {}..={}; recording continues with a gap",
                max_timeline_seq.saturating_add(1),
                min_cand - 1
            );
            self.pending_epoch_discontinuity = true;
        }
    }

    /// Adds or merges `entry`; returns how much the recorded duration changed.
    pub(super) fn insert(&mut self, mut entry: TimelineEntry) -> f64 {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|existing| existing.identity == entry.identity)
        {
            existing.discontinuity |= entry.discontinuity;
            if existing.uri.is_empty() && !entry.uri.is_empty() {
                existing.uri = entry.uri;
            }
            return 0.0;
        }
        let mut delta = entry.duration;
        let mut removed = Vec::new();
        self.entries.retain(|existing| {
            let replace = if entry.part_index.is_none() {
                existing.media_sequence == entry.media_sequence
            } else {
                existing.media_sequence == entry.media_sequence
                    && existing.part_index == entry.part_index
            };
            if replace {
                entry.discontinuity |= existing.discontinuity;
                delta -= existing.duration;
                if existing.path != entry.path {
                    removed.push(existing.path.clone());
                }
            }
            !replace
        });
        self.entries.push(entry);
        sort_timeline(&mut self.entries);
        for path in removed {
            let _ = fs::remove_file(path);
        }
        delta
    }

    /// Records one downloaded batch in playlist order: landed segments join
    /// the timeline, skipped ones leave a gap that the next landed segment
    /// marks as a discontinuity. Returns the change in recorded duration, or
    /// an error once more than [`MAX_CONSECUTIVE_SKIPS`] segments in a row
    /// were skipped.
    pub(super) fn record_batch(
        &mut self,
        prepared: &[PreparedSegment],
        completed: &HashSet<PathBuf>,
        skipped: &SkippedSegments,
    ) -> Result<f64, String> {
        let mut delta = 0.0;
        for item in prepared {
            if let Some(error) = skipped.get(&item.path) {
                let _ = fs::remove_file(&item.path);
                self.skipped.insert(item.identity.clone());
                self.pending_epoch_discontinuity = true;
                self.consecutive_skips += 1;
                eprintln!(
                    "HLS live segment {} skipped after retries, recording continues with a gap: {error}",
                    item.timeline_sequence
                );
                if self.consecutive_skips > MAX_CONSECUTIVE_SKIPS {
                    return Err(format!(
                        "直播连续 {} 个分片无法下载：{error}",
                        self.consecutive_skips
                    ));
                }
                continue;
            }
            if !completed.contains(&item.path) {
                continue;
            }
            self.consecutive_skips = 0;
            if self.entries.is_empty() {
                self.first_program_date = item.segment.program_date_time;
            }
            let discontinuity =
                item.segment.discontinuity || std::mem::take(&mut self.pending_epoch_discontinuity);
            delta += self.insert(TimelineEntry {
                identity: item.identity.clone(),
                uri: stable_media_url(&item.segment.uri),
                media_sequence: item.timeline_sequence,
                part_index: item.segment.part_index,
                path: item.path.clone(),
                duration: item.segment.duration.max(0.0),
                discontinuity,
                init_map_path: item.init_map_path.clone(),
            });
            self.unsaved += 1;
        }
        Ok(delta)
    }

    /// Writes `live_state.json` and `local.m3u8` now.
    pub(super) fn persist(&mut self, task_dir: &Path, target_duration: f64) -> Result<(), String> {
        self.save(&task_dir.join("live_state.json"))?;
        write_timeline_playlist(task_dir, target_duration, &self.entries, false)?;
        self.unsaved = 0;
        self.last_saved = Some(std::time::Instant::now());
        Ok(())
    }

    /// Writes the live state every [`LIVE_SAVE_EVERY_SEGMENTS`] segments or
    /// every [`LIVE_SAVE_INTERVAL`], so a long recording does not rewrite and
    /// fsync its whole timeline for every segment.
    pub(super) fn persist_throttled(
        &mut self,
        task_dir: &Path,
        target_duration: f64,
    ) -> Result<(), String> {
        if self.unsaved == 0 {
            return Ok(());
        }
        let due = self.unsaved >= LIVE_SAVE_EVERY_SEGMENTS
            || self
                .last_saved
                .is_none_or(|saved| saved.elapsed() >= LIVE_SAVE_INTERVAL);
        if due {
            self.persist(task_dir, target_duration)?;
        }
        Ok(())
    }

    pub(super) fn save(&self, path: &Path) -> Result<(), String> {
        let segments: Vec<serde_json::Value> = self
            .entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "identity": entry.identity,
                    "uri": entry.uri,
                    "media_sequence": entry.media_sequence,
                    "part_index": entry.part_index,
                    "path": playlist_leaf(&entry.path),
                    "duration": entry.duration,
                    "discontinuity": entry.discontinuity,
                    "init_map_path": entry.init_map_path.as_deref().map(playlist_leaf),
                })
            })
            .collect();
        write_text_atomic(
            path,
            &serde_json::json!({
                "version": 2,
                "sequence_offset": self.sequence_offset,
                "pending_epoch_discontinuity": self.pending_epoch_discontinuity,
                "first_program_date": self.first_program_date,
                "segments": segments,
            })
            .to_string(),
        )
    }
}

pub(super) fn write_buffered_preview(
    task_dir: &Path,
    previous: &[TimelineEntry],
    prepared: &[PreparedSegment],
    completed: &HashSet<PathBuf>,
    target_duration: f64,
    external_audio: bool,
) -> Result<(), String> {
    let entries = buffered_entries(previous, prepared, completed, true);
    if entries.is_empty() {
        return Ok(());
    }
    write_timeline_playlist(task_dir, target_duration, &entries, false)?;
    if external_audio && !task_dir.join("audio/local.m3u8").is_file() {
        return Ok(());
    }
    let master = if external_audio {
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/preview-audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"audio\"\npreview-video.m3u8\n"
    } else {
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:BANDWIDTH=1\npreview-video.m3u8\n"
    };
    write_text_atomic(&task_dir.join("preview.m3u8"), master)
}

pub(super) fn buffered_entries(
    previous: &[TimelineEntry],
    prepared: &[PreparedSegment],
    completed: &HashSet<PathBuf>,
    contiguous_only: bool,
) -> Vec<TimelineEntry> {
    let mut entries = previous.to_vec();
    // 并行下载会乱序完成；只发布无缺口的前缀，不能让播放器跳过尚未落盘的片段。
    for item in prepared.iter().take_while(|item| {
        !contiguous_only || !item.needs_download || completed.contains(&item.path)
    }) {
        // 点播的 previous 为空；prepared 已去重，不再逐片扫描刚追加的前缀。
        let mut discontinuity = item.segment.discontinuity;
        if !previous.is_empty() {
            entries.retain(|entry| {
                let replace = entry.identity == item.identity
                    || (entry.media_sequence == item.timeline_sequence
                        && (item.segment.part_index.is_none()
                            || entry.part_index == item.segment.part_index));
                if replace {
                    discontinuity |= entry.discontinuity;
                }
                !replace
            });
        }
        entries.push(TimelineEntry {
            identity: item.identity.clone(),
            uri: stable_media_url(&item.segment.uri),
            media_sequence: item.timeline_sequence,
            part_index: item.segment.part_index,
            path: item.path.clone(),
            duration: item.segment.duration.max(0.0),
            discontinuity,
            init_map_path: item.init_map_path.clone(),
        });
    }
    sort_timeline(&mut entries);
    entries
}

pub(super) fn write_timeline_playlist(
    task_dir: &Path,
    target_duration: f64,
    entries: &[TimelineEntry],
    complete: bool,
) -> Result<(), String> {
    write_text_atomic(
        &task_dir.join("local.m3u8"),
        &timeline_playlist(target_duration, entries, complete),
    )
}

pub(super) fn timeline_playlist(
    target_duration: f64,
    entries: &[TimelineEntry],
    complete: bool,
) -> String {
    let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:9\n");
    text.push_str(if complete {
        "#EXT-X-PLAYLIST-TYPE:VOD\n"
    } else {
        "#EXT-X-PLAYLIST-TYPE:EVENT\n"
    });
    let media_sequence = entries
        .first()
        .map(|entry| entry.media_sequence)
        .unwrap_or(0);
    text.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{media_sequence}\n",
        target_duration.max(1.0).ceil() as u64
    ));
    let mut current_map = None;
    for entry in entries {
        let map = entry
            .init_map_path
            .as_deref()
            .map(playlist_leaf)
            .filter(|leaf| !leaf.is_empty());
        if map != current_map {
            if let Some(ref map) = map {
                text.push_str(&format!("#EXT-X-MAP:URI=\"segments/{map}\"\n"));
            }
            current_map = map.clone();
        }
        if entry.discontinuity {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        text.push_str(&format!(
            "#EXTINF:{:.3},\nsegments/{}\n",
            entry.duration.max(0.0),
            playlist_leaf(&entry.path)
        ));
    }
    if complete {
        text.push_str("#EXT-X-ENDLIST\n");
    }
    text
}
