//! Subtitles.

use super::*;

pub(super) fn save_dash_subtitles(
    task_dir: &Path,
    tracks: &[Representation],
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    vod: &mut DashCheckpoint,
) {
    if tracks.is_empty() {
        return;
    }
    let subs_dir = task_dir.join("subs");
    let Ok(()) = fs::create_dir_all(&subs_dir) else {
        return;
    };
    let mut used = std::collections::BTreeSet::new();
    for track in tracks {
        let label = unique_subtitle_label(&[&track.lang, &track.label, &track.id], &mut used);
        let _ = download_dash_subtitle_track(
            track, &subs_dir, &label, headers, proxy, control, task_dir, vod,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn download_dash_subtitle_track(
    track: &Representation,
    subs_dir: &Path,
    label: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    control: &Path,
    task_dir: &Path,
    vod: &mut DashCheckpoint,
) -> Result<PathBuf, String> {
    let work = subs_dir.join(label);
    fs::create_dir_all(&work).map_err(|error| error.to_string())?;
    let mut files = Vec::new();
    if let Some(init) = &track.init {
        files.push(resume_or_fetch(
            init,
            track.init_range,
            headers,
            proxy,
            &work.join("init.bin"),
            control,
            task_dir,
            "init",
            &format!("sub-{label}-init"),
            &track.id,
            &track.mime,
            true,
            vod,
            RetryPolicy::vod(),
        )?);
    }
    let mut media_count = 0usize;
    for (index, media) in track.media.iter().enumerate() {
        if matches!(read_control(control).as_str(), "pause" | "cancel") {
            return Err(control_stop_error(control));
        }
        files.push(resume_or_fetch(
            media,
            track.media_ranges[index],
            headers,
            proxy,
            &work.join(format!("{index:06}.bin")),
            control,
            task_dir,
            "subtitle",
            &format!("sub-{label}-{index}"),
            &track.id,
            &track.mime,
            true,
            vod,
            RetryPolicy::vod(),
        )?);
        media_count += 1;
    }
    if files.is_empty() || media_count == 0 {
        return Err("empty subtitle track".into());
    }
    let mime = track.mime.to_ascii_lowercase();
    let codecs = track.codecs.to_ascii_lowercase();
    let vtt_path = subs_dir.join(format!("{label}.vtt"));
    if mime.starts_with("text/vtt") || (track.init.is_none() && codecs.starts_with("wvtt")) {
        let texts: Vec<String> = files
            .iter()
            .map(fs::read_to_string)
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?;
        let merged = merge_webvtt_segments(&texts);
        if !has_cues(&merged) {
            return Err("subtitle track has no cues".into());
        }
        fs::write(&vtt_path, merged.as_bytes()).map_err(|error| error.to_string())?;
    } else if mime == "application/ttml+xml" {
        let ttml_path = subs_dir.join(format!("{label}.ttml"));
        let texts: Vec<String> = files
            .iter()
            .filter(|path| !is_init_file(path))
            .map(fs::read_to_string)
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?;
        let merged = merge_ttml_documents(&texts)?;
        crate::media::checkpoint::write_text_atomic(&ttml_path, &merged)?;
        return Ok(ttml_path);
    } else if codecs.starts_with("wvtt") || codecs.starts_with("stpp") || mime == "application/mp4"
    {
        let joined = work.join("subtitle.mp4");
        crate::media::merge::concat_files(&files, &joined)?;
        let ffmpeg =
            crate::media::merge::locate_ffmpeg().ok_or_else(|| "ffmpeg not found".to_string())?;
        let converted = work.join("converted.vtt");
        let mut command = Command::new(ffmpeg);
        command
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-protocol_whitelist",
                "file,crypto",
                "-i",
            ])
            .arg(&joined);
        crate::media::merge::run_ffmpeg_to_output(
            &mut command,
            &converted,
            &work.join("subtitle.ffmpeg.log"),
            control,
        )?;
        let merged = fs::read_to_string(&converted).map_err(|error| error.to_string())?;
        if !has_cues(&merged) {
            let _ = fs::remove_file(&converted);
            return Err("ffmpeg produced empty DASH subtitles".into());
        }
        crate::atomic_replace::replace_file(&converted, &vtt_path)
            .map_err(|error| error.to_string())?;
        let _ = fs::remove_file(&joined);
    } else {
        return Err(format!("unsupported DASH subtitle format {mime} {codecs}"));
    }
    if let Ok(merged) = fs::read_to_string(&vtt_path) {
        if has_cues(&merged) {
            let _ = fs::write(vtt_path.with_extension("srt"), webvtt_to_srt(&merged));
        }
    }
    Ok(vtt_path)
}

/// Joins segmented TTML documents into one: the first document keeps its
/// head, and the body children of every later document are appended to its
/// body. The result is parsed again, so a merge that is not well-formed XML
/// (for example a namespace prefix the first root does not declare) fails
/// instead of producing a file players reject.
pub(super) fn merge_ttml_documents(texts: &[String]) -> Result<String, String> {
    fn parse(text: &str) -> Result<roxmltree::Document<'_>, String> {
        roxmltree::Document::parse(text).map_err(|error| format!("DASH TTML 字幕无效：{error}"))
    }
    fn body_of<'a, 'input>(
        document: &'a roxmltree::Document<'input>,
    ) -> Option<roxmltree::Node<'a, 'input>> {
        document
            .root_element()
            .children()
            .find(|node| node.is_element() && node.tag_name().name() == "body")
    }
    let (first, rest) = texts.split_first().ok_or("empty subtitle track")?;
    let mut appended = String::new();
    for text in rest {
        let document = parse(text)?;
        if let Some(body) = body_of(&document) {
            for child in body.children().filter(|node| node.is_element()) {
                appended.push_str(&text[child.range()]);
                appended.push('\n');
            }
        }
    }
    let document = parse(first)?;
    let body = body_of(&document).ok_or("DASH TTML 字幕缺少 body")?;
    let range = body.range();
    let source = &first[range.clone()];
    let merged = if source.ends_with("/>") {
        // `<body .../>`: reopen it to hold the appended children.
        let name_end = source[1..]
            .find(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
            .map_or(source.len(), |index| index + 1);
        let name = &source[1..name_end];
        format!(
            "{}{}>{appended}</{name}>{}",
            &first[..range.start],
            source[..source.len() - 2].trim_end(),
            &first[range.end..]
        )
    } else {
        let close = range.start + source.rfind("</").ok_or("DASH TTML 字幕 body 未闭合")?;
        format!("{}{appended}{}", &first[..close], &first[close..])
    };
    parse(&merged)?;
    Ok(merged)
}

#[cfg(test)]
mod ttml_tests {
    use super::merge_ttml_documents;

    #[test]
    fn ttml_segments_merge_into_one_document() {
        let doc = |cue: &str| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tt xmlns=\"http://www.w3.org/ns/ttml\" xmlns:tts=\"http://www.w3.org/ns/ttml#styling\"><head/><body><div><p begin=\"{cue}\" end=\"{cue}\">{cue}</p></div></body></tt>"
            )
        };
        let merged = merge_ttml_documents(&[
            doc("00:00:01.000"),
            doc("00:00:02.000"),
            doc("00:00:03.000"),
        ])
        .unwrap();
        let document = roxmltree::Document::parse(&merged).unwrap();
        assert_eq!(merged.matches("<?xml").count(), 1);
        assert_eq!(
            document
                .descendants()
                .filter(|node| node.tag_name().name() == "p")
                .count(),
            3
        );
        let empty_body = "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body/></tt>".to_string();
        let merged = merge_ttml_documents(&[empty_body, doc("00:00:04.000")]).unwrap();
        assert!(merged.contains("00:00:04.000"));
        // A prefix the first root does not declare cannot be merged silently.
        let styled =
            "<tt xmlns=\"http://www.w3.org/ns/ttml\" xmlns:x=\"urn:x\"><body><x:div/></body></tt>"
                .to_string();
        let plain = "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body/></tt>".to_string();
        assert!(merge_ttml_documents(&[plain, styled]).is_err());
        assert!(merge_ttml_documents(&["<tt>".to_string()]).is_err());
    }
}
