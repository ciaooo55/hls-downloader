//! Preview.

use super::*;

pub(super) fn write_dash_preview_track(
    path: &Path,
    files: &[PathBuf],
    durations: &[f64],
    complete: bool,
) -> Result<bool, String> {
    let skip_init = files
        .first()
        .and_then(|path| path.file_name())
        .is_some_and(|name| name.to_string_lossy().contains("init"));
    let count = files.len().saturating_sub(usize::from(skip_init));
    // 清单未提供准确时间轴时等待成品，不能用固定 4 秒伪造可播放范围。
    // 多 Period 拼接时内嵌的初始化段不占播放时长。
    if count == 0
        || durations.len() < count
        || files
            .iter()
            .skip(usize::from(skip_init))
            .zip(durations)
            .any(|(file, duration)| {
                !is_init_file(file) && (!duration.is_finite() || *duration <= 0.0)
            })
    {
        return Ok(false);
    }
    let target = durations
        .iter()
        .copied()
        .filter(|duration| duration.is_finite())
        .fold(1.0, f64::max)
        .ceil() as u64;
    let mut text = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:{}\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n", if complete { "VOD" } else { "EVENT" });
    if skip_init {
        text.push_str(&format!(
            "#EXT-X-MAP:URI=\"{}\"\n",
            playlist_leaf(&files[0])
        ));
    }
    for (file, duration) in files.iter().skip(usize::from(skip_init)).zip(durations) {
        if is_init_file(file) {
            push_period_map(&mut text, file);
            continue;
        }
        if is_period_start(file) {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        text.push_str(&format!(
            "#EXTINF:{duration:.6},\n{}\n",
            playlist_leaf(file)
        ));
    }
    if complete {
        text.push_str("#EXT-X-ENDLIST\n");
    }
    crate::media::checkpoint::write_text_atomic(path, &text)?;
    Ok(true)
}

pub(super) fn write_dash_preview_master(task_dir: &Path, audio: bool) -> Result<(), String> {
    if audio && !task_dir.join("audio/preview-audio.m3u8").is_file() {
        return Ok(());
    }
    let master = if audio {
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/preview-audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"audio\"\npreview-video.m3u8\n"
    } else {
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:BANDWIDTH=1\npreview-video.m3u8\n"
    };
    crate::media::checkpoint::write_text_atomic(&task_dir.join("preview.m3u8"), master)
}

pub(super) fn write_dash_playlist(task_dir: &Path, files: &[PathBuf]) -> Result<(), String> {
    let mut text = String::from(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n",
    );
    let skip_init = files
        .first()
        .and_then(|path| path.file_name())
        .is_some_and(|name| name.to_string_lossy().contains("init"));
    if skip_init {
        text.push_str(&format!(
            "#EXT-X-MAP:URI=\"{}\"\n",
            playlist_leaf(&files[0])
        ));
    }
    for file in files.iter().skip(usize::from(skip_init)) {
        if is_init_file(file) {
            push_period_map(&mut text, file);
            continue;
        }
        if is_period_start(file) {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        text.push_str(&format!("#EXTINF:4.000,\n{}\n", playlist_leaf(file)));
    }
    text.push_str("#EXT-X-ENDLIST\n");
    fs::write(task_dir.join("local.m3u8"), text).map_err(|error| error.to_string())
}

pub(super) fn is_init_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().contains("init"))
}

pub(super) fn is_period_start(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with("-period.m4s"))
}

// 后续 Period 的初始化段与前一个不同：标记不连续并切换 EXT-X-MAP。
pub(super) fn push_period_map(text: &mut String, file: &Path) {
    text.push_str(&format!(
        "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"{}\"\n",
        playlist_leaf(file)
    ));
}

pub(super) fn playlist_leaf(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("seg.bin");
    if name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        && !name.contains("..")
    {
        name.to_string()
    } else {
        "seg.bin".into()
    }
}
