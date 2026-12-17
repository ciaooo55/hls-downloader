//! Subtitles.

use super::*;

#[derive(Default)]
pub(super) struct LiveSubSession {
    pub(super) tracks: Vec<LiveSubTrack>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct LiveSubSegmentMeta {
    pub(super) init_map_file: Option<String>,
    pub(super) discontinuity: bool,
}

pub(super) struct LiveSubTrack {
    pub(super) key: String,
    pub(super) language: String,
    pub(super) name: String,
    pub(super) uri: String,
    pub(super) seen: BTreeSet<String>,
    pub(super) count: usize,
    pub(super) segments: Vec<LiveSubSegmentMeta>,
    pub(super) discontinuity_sequence: Option<u64>,
    pub(super) pending_discontinuity: Option<u64>,
    pub(super) map_cache: HashMap<String, PathBuf>,
}

impl LiveSubSession {
    pub(super) fn load(task_dir: &Path, tracks: &[Rendition]) -> Self {
        let mut session = Self::default();
        let saved = fs::read_to_string(task_dir.join("live_subtitles.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        for track in tracks {
            let Some(uri) = &track.uri else {
                continue;
            };
            let key = live_subtitle_key(track);
            let mut item = LiveSubTrack {
                key: key.clone(),
                language: track.language.clone(),
                name: track.name.clone(),
                uri: uri.clone(),
                seen: BTreeSet::new(),
                count: 0,
                segments: Vec::new(),
                discontinuity_sequence: None,
                pending_discontinuity: None,
                map_cache: HashMap::new(),
            };
            if let Some(saved_tracks) = saved
                .as_ref()
                .and_then(|value| value.get("tracks"))
                .and_then(|value| value.as_array())
            {
                if let Some(found) = saved_tracks.iter().find(|entry| {
                    entry.get("uri").and_then(|value| value.as_str()) == Some(uri.as_str())
                        || entry.get("key").and_then(|value| value.as_str()) == Some(key.as_str())
                }) {
                    item.count = found
                        .get("count")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0) as usize;
                    item.discontinuity_sequence = found
                        .get("discontinuity_sequence")
                        .and_then(serde_json::Value::as_u64);
                    item.pending_discontinuity = found
                        .get("pending_discontinuity")
                        .and_then(serde_json::Value::as_u64);
                    if let Some(seen) = found.get("seen").and_then(|value| value.as_array()) {
                        item.seen = seen
                            .iter()
                            .filter_map(|value| value.as_str().map(str::to_string))
                            .collect();
                    }
                    if let Some(saved_segments) =
                        found.get("segments").and_then(|value| value.as_array())
                    {
                        item.segments = saved_segments
                            .iter()
                            .map(|entry| {
                                let init_map_file = entry
                                    .get("init_map_file")
                                    .and_then(|value| value.as_str())
                                    .filter(|leaf| {
                                        !leaf.is_empty() && playlist_leaf(Path::new(leaf)) == *leaf
                                    })
                                    .map(str::to_string);
                                let discontinuity = entry
                                    .get("discontinuity")
                                    .and_then(|value| value.as_bool())
                                    .unwrap_or(false);
                                LiveSubSegmentMeta {
                                    init_map_file,
                                    discontinuity,
                                }
                            })
                            .collect();
                    }
                }
            }
            session.tracks.push(item);
        }
        session
    }

    /// 恢复直播续录前已持久化的字幕轨（例如在主清单加载前就点击“停止并保存”）。
    pub(super) fn load_saved(task_dir: &Path) -> Self {
        let mut session = Self::default();
        let Some(saved_tracks) = fs::read_to_string(task_dir.join("live_subtitles.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| value.get("tracks").cloned())
            .and_then(|value| value.as_array().cloned())
        else {
            return session;
        };
        for found in saved_tracks {
            let Some(key) = found
                .get("key")
                .and_then(serde_json::Value::as_str)
                .filter(|key| !key.is_empty() && playlist_leaf(Path::new(key)) == *key)
            else {
                continue;
            };
            let count = found
                .get("count")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize;
            if count == 0 {
                continue;
            }
            let segments = found
                .get("segments")
                .and_then(serde_json::Value::as_array)
                .map(|saved_segments| {
                    saved_segments
                        .iter()
                        .map(|entry| {
                            let init_map_file = entry
                                .get("init_map_file")
                                .and_then(serde_json::Value::as_str)
                                .filter(|leaf| {
                                    !leaf.is_empty() && playlist_leaf(Path::new(leaf)) == *leaf
                                })
                                .map(str::to_string);
                            let discontinuity = entry
                                .get("discontinuity")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            LiveSubSegmentMeta {
                                init_map_file,
                                discontinuity,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            session.tracks.push(LiveSubTrack {
                key: key.to_string(),
                language: found
                    .get("language")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: found
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                uri: found
                    .get("uri")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                seen: BTreeSet::new(),
                count,
                segments,
                discontinuity_sequence: found
                    .get("discontinuity_sequence")
                    .and_then(serde_json::Value::as_u64),
                pending_discontinuity: found
                    .get("pending_discontinuity")
                    .and_then(serde_json::Value::as_u64),
                map_cache: HashMap::new(),
            });
        }
        session
    }

    pub(super) fn capture(
        &mut self,
        headers: &HashMap<String, String>,
        proxy: &str,
        task_dir: &Path,
        control: &Path,
    ) {
        if self.tracks.is_empty() {
            return;
        }
        for track in &mut self.tracks {
            let _ = capture_live_subtitle_track(track, headers, proxy, task_dir, control);
        }
        self.save(task_dir);
    }

    pub(super) fn save(&self, task_dir: &Path) {
        let tracks: Vec<serde_json::Value> = self
            .tracks
            .iter()
            .map(|track| {
                let segments: Vec<serde_json::Value> = track
                    .segments
                    .iter()
                    .map(|meta| {
                        serde_json::json!({
                            "init_map_file": meta.init_map_file,
                            "discontinuity": meta.discontinuity,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "key": track.key,
                    "language": track.language,
                    "name": track.name,
                    "uri": track.uri,
                    "count": track.count,
                    "discontinuity_sequence": track.discontinuity_sequence,
                    "pending_discontinuity": track.pending_discontinuity,
                    "seen": track.seen.iter().cloned().collect::<Vec<_>>(),
                    "segments": segments,
                })
            })
            .collect();
        let _ = write_text_atomic(
            &task_dir.join("live_subtitles.json"),
            &serde_json::json!({ "tracks": tracks }).to_string(),
        );
    }

    /// `media_start`: the first recorded video segment's start on the 90 kHz clock.
    pub(super) fn publish(&self, task_dir: &Path, media_start: Option<u64>) -> Vec<PathBuf> {
        if self.tracks.is_empty() {
            return Vec::new();
        }
        let sub_dir = task_dir.join("subs");
        let _ = fs::create_dir_all(&sub_dir);
        let mut published = Vec::new();
        let mut used = BTreeSet::new();
        for track in &self.tracks {
            let cache = task_dir.join("live-subtitles").join(&track.key);
            let mut init_cache: HashMap<String, Arc<str>> = HashMap::new();
            let mut segments = Vec::new();
            for index in 0..track.count {
                let path = cache.join(format!("{index:08}.vtt"));
                if let Ok(text) = read_subtitle_text(&path) {
                    let meta = track.segments.get(index);
                    let init_header = meta
                        .and_then(|entry| entry.init_map_file.as_deref())
                        .and_then(|leaf| {
                            if leaf.is_empty() || playlist_leaf(Path::new(leaf)) != leaf {
                                return None;
                            }
                            if let Some(cached) = init_cache.get(leaf) {
                                return Some(cached.clone());
                            }
                            let loaded =
                                Arc::<str>::from(read_subtitle_text(&cache.join(leaf)).ok()?);
                            init_cache.insert(leaf.to_string(), loaded.clone());
                            Some(loaded)
                        });
                    segments.push(WebVttSegment {
                        text,
                        init_header,
                        discontinuity: meta.is_some_and(|entry| entry.discontinuity),
                    });
                }
            }
            let merged = merge_webvtt_entries(&segments, media_start);
            if !has_cues(&merged) {
                continue;
            }
            let label =
                unique_subtitle_label(&[&track.language, &track.name, &track.key], &mut used);
            let vtt = sub_dir.join(format!("{label}.vtt"));
            if fs::write(&vtt, &merged).is_ok() {
                let _ = fs::write(vtt.with_extension("srt"), webvtt_to_srt(&merged));
                published.push(vtt);
            }
        }
        published
    }
}

pub(super) fn ensure_subtitle_init_map(
    init_map: &InitMap,
    headers: &HashMap<String, String>,
    proxy: &str,
    cache_dir: &Path,
    control: &Path,
    key_cache: &mut HashMap<String, Vec<u8>>,
    map_cache: &mut HashMap<String, PathBuf>,
) -> Result<PathBuf, String> {
    let path = ensure_init_map(
        init_map, headers, proxy, cache_dir, control, key_cache, map_cache,
    )?;
    if file_len(&path) > crate::media::MAX_MANIFEST_BYTES {
        return Err("HLS subtitle EXT-X-MAP exceeds size limit".into());
    }
    Ok(path)
}

pub(super) fn read_subtitle_text(path: &Path) -> Result<String, String> {
    if file_len(path) > crate::media::MAX_MANIFEST_BYTES {
        return Err("HLS subtitle segment exceeds size limit".into());
    }
    fs::read_to_string(path).map_err(|error| error.to_string())
}

pub(super) fn live_subtitle_key(track: &Rendition) -> String {
    let raw = if !track.language.is_empty() {
        track.language.as_str()
    } else if !track.name.is_empty() {
        track.name.as_str()
    } else {
        track.uri.as_deref().unwrap_or("sub")
    };
    let base = sanitize_label(raw, "sub");
    let stable = track
        .uri
        .as_deref()
        .map(stable_media_url)
        .unwrap_or_default();
    if stable.is_empty() {
        return base;
    }
    let digest = crate::crypto_lite::sha256_hex(stable.as_bytes());
    format!("{base}-{}", &digest[..8])
}

pub(super) fn capture_live_subtitle_track(
    track: &mut LiveSubTrack,
    headers: &HashMap<String, String>,
    proxy: &str,
    task_dir: &Path,
    control: &Path,
) -> Result<(), String> {
    let (status, body, final_url) = fetch_manifest_bytes(
        &track.uri,
        headers,
        proxy,
        true,
        crate::media::MAX_MANIFEST_BYTES,
    )
    .map_err(|error| error.to_string())?;
    if status != 200 && status != 206 {
        return Ok(());
    }
    let cache = task_dir.join("live-subtitles").join(&track.key);
    fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
    let text = std::str::from_utf8(&body).map_err(|_| "HLS 文本不是 UTF-8")?;
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("WEBVTT") {
        let identity = crate::crypto_lite::sha256_hex(&body);
        if !track.seen.contains(&identity) {
            let path = cache.join(format!("{:08}.vtt", track.count));
            write_text_atomic(&path, text)?;
            track.seen.insert(identity);
            if track.segments.len() < track.count {
                track
                    .segments
                    .resize_with(track.count, LiveSubSegmentMeta::default);
            }
            track.segments.truncate(track.count);
            track.segments.push(LiveSubSegmentMeta::default());
            track.count += 1;
        }
        return Ok(());
    }
    let playlist = match parse_playlist(text, &final_url) {
        Ok(parsed) if !parsed.is_master => parsed,
        _ => return Ok(()),
    };
    let mut keys = HashMap::new();
    for segment in playlist.segments {
        let identity = segment_identity(&segment);
        if track.seen.contains(&identity) {
            continue;
        }
        let new_epoch = track
            .discontinuity_sequence
            .is_some_and(|previous| previous != segment.discontinuity_sequence);
        if segment.discontinuity
            && track
                .discontinuity_sequence
                .is_none_or(|previous| segment.discontinuity_sequence > previous)
        {
            track
                .pending_discontinuity
                .get_or_insert(segment.media_sequence);
        }
        if segment.gap {
            continue;
        }
        let at_pending_boundary = track
            .pending_discontinuity
            .is_some_and(|boundary| segment.media_sequence >= boundary);
        let init_map_file = match segment.init_map.as_ref() {
            Some(init_map) => match ensure_subtitle_init_map(
                init_map,
                headers,
                proxy,
                &cache,
                control,
                &mut keys,
                &mut track.map_cache,
            ) {
                Ok(path) => Some(playlist_leaf(&path)),
                Err(_) => continue,
            },
            None => None,
        };
        let key = match segment
            .key
            .as_ref()
            .map(|key| load_key(key, headers, proxy, control, &mut keys))
            .transpose()
        {
            Ok(key) => key,
            Err(_) => continue,
        };
        let path = cache.join(format!("{:08}.vtt", track.count));
        if download_segment(
            &segment,
            headers,
            proxy,
            &path,
            control,
            key.as_ref(),
            segment.key.as_ref(),
            segment.media_sequence,
            true,
            RetryPolicy::vod(),
        )
        .is_ok()
            && file_len(&path) > 0
        {
            if track.segments.len() < track.count {
                track
                    .segments
                    .resize_with(track.count, LiveSubSegmentMeta::default);
            }
            track.segments.truncate(track.count);
            track.segments.push(LiveSubSegmentMeta {
                init_map_file,
                discontinuity: at_pending_boundary || new_epoch,
            });
            track.seen.insert(identity);
            track.count += 1;
            track.discontinuity_sequence = Some(segment.discontinuity_sequence);
            if at_pending_boundary {
                track.pending_discontinuity = None;
            }
        } else {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

// 字幕清单必须按 WebVTT 合并，不能递归进入需要音视频流的 MP4 合流路径。
pub(super) fn download_vod_subtitle(
    uri: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    output: &Path,
    control: &Path,
    media_start: Option<u64>,
) -> Result<(), String> {
    match read_control(control).as_str() {
        "cancel" => return Err("canceled".into()),
        "pause" => return Err("paused".into()),
        _ => {}
    }
    let (status, body, final_url) =
        fetch_manifest_bytes(uri, headers, proxy, true, crate::media::MAX_MANIFEST_BYTES)
            .map_err(|error| error.to_string())?;
    if status != 200 && status != 206 {
        return Err(format!("HLS subtitle HTTP {status}"));
    }
    let text = std::str::from_utf8(&body).map_err(|_| "HLS 文本不是 UTF-8")?;
    let merged = if text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("WEBVTT")
    {
        // A single WebVTT file still maps its cues through X-TIMESTAMP-MAP.
        merge_webvtt_entries(
            &[WebVttSegment {
                text: text.to_owned(),
                ..WebVttSegment::default()
            }],
            media_start,
        )
    } else {
        let playlist = parse_playlist(text, &final_url)?;
        if playlist.is_master {
            return Err("HLS subtitle rendition must reference a media playlist".into());
        }
        let cache = output.with_extension("segments");
        fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
        let mut keys = HashMap::new();
        let mut maps = HashMap::new();
        let mut map_texts: HashMap<PathBuf, Arc<str>> = HashMap::new();
        let mut segments = Vec::new();
        let mut pending_discontinuity = false;
        for (index, segment) in playlist.segments.iter().enumerate() {
            if segment.discontinuity {
                pending_discontinuity = true;
            }
            if segment.gap {
                continue;
            }
            let discontinuity = std::mem::take(&mut pending_discontinuity);
            let init_header = match segment.init_map.as_ref() {
                Some(init_map) => {
                    let init_path = ensure_subtitle_init_map(
                        init_map, headers, proxy, &cache, control, &mut keys, &mut maps,
                    )?;
                    if let Some(cached) = map_texts.get(&init_path) {
                        Some(cached.clone())
                    } else {
                        let loaded = Arc::<str>::from(read_subtitle_text(&init_path)?);
                        map_texts.insert(init_path, loaded.clone());
                        Some(loaded)
                    }
                }
                None => None,
            };
            let key = segment
                .key
                .as_ref()
                .map(|key| load_key(key, headers, proxy, control, &mut keys))
                .transpose()?;
            let path = cache.join(format!("{index:08}.vtt"));
            download_segment(
                segment,
                headers,
                proxy,
                &path,
                control,
                key.as_ref(),
                segment.key.as_ref(),
                segment.media_sequence,
                true,
                RetryPolicy::vod(),
            )?;
            segments.push(WebVttSegment {
                text: read_subtitle_text(&path)?,
                init_header,
                discontinuity,
            });
        }
        merge_webvtt_entries(&segments, media_start)
    };
    if !has_cues(&merged) {
        return Err("HLS subtitle contains no WebVTT cues".into());
    }
    match read_control(control).as_str() {
        "cancel" => return Err("canceled".into()),
        "pause" => return Err("paused".into()),
        _ => {}
    }
    fs::write(output, &merged).map_err(|error| error.to_string())?;
    fs::write(output.with_extension("srt"), webvtt_to_srt(&merged))
        .map_err(|error| error.to_string())
}
