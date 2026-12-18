//! 只清理默认安装版任务库明确记录的缓存，不扫描下载目录。

use super::*;
use rusqlite::{Connection, OpenFlags};

pub fn cleanup_uninstall_cache() -> Result<(), String> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or("无法定位本地用户目录")?;
    let root = PathBuf::from(local).join("HLS Downloader").join("v7");
    let db = root.join("data.db");
    if !root.is_absolute() || db != crate::default_v7_database_path() {
        return Err("当前使用自定义数据目录".into());
    }
    if db.try_exists().map_err(|e| e.to_string())? {
        for path in [root.parent().unwrap(), &root, &db] {
            if is_link_metadata(&fs::symlink_metadata(path).map_err(|e| e.to_string())?) {
                return Err("拒绝通过重解析路径清理用户数据".into());
            }
        }
        crate::claim_v7_instance()?;
        cleanup_database_cache(&db)?;
        let exports = hls_client::profile_paths::browser_export_dir(&db)?;
        if exports.try_exists().map_err(|e| e.to_string())? {
            clean_directory(&exports, "browser-exports")?;
        }
    }
    let updates = hls_client::update_install::update_root();
    if updates.try_exists().map_err(|e| e.to_string())? {
        for path in [updates.parent().unwrap(), &updates] {
            if is_link_metadata(&fs::symlink_metadata(path).map_err(|e| e.to_string())?) {
                return Err("拒绝通过重解析路径清理更新缓存".into());
            }
        }
        clean_directory(&updates, "updates")?;
        let _ = fs::remove_dir(updates.parent().unwrap());
    }
    Ok(())
}

fn cleanup_database_cache(db: &Path) -> Result<(), String> {
    // 只读打开，不能为卸载创建、迁移或修复任务库。
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let mut query = connection
        .prepare(
            "SELECT t.task_id,s.spec_json,json_extract(t.snapshot_json,'$.output_path')
         FROM tasks t JOIN task_specs s ON s.task_id=t.task_id",
        )
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    // 先核对全部任务，再删除文件。另一个任务的成品也可能位于此任务目录内。
    let mut dirs = Vec::new();
    let mut protected = HashSet::new();
    for row in rows {
        let (id, json, output) = row.map_err(|e| e.to_string())?;
        let spec: TaskSpec = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        for path in [output, spec.local_source_path.clone()]
            .into_iter()
            .flatten()
        {
            if !path.is_empty() {
                protected.extend(
                    logical_canonical(Path::new(&path))
                        .ancestors()
                        .map(Path::to_owned),
                );
            }
        }
        if !id
            .strip_prefix("task-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        let dir = TaskPaths::task_dir_for(&id, &spec)?;
        if !dir.is_absolute() || !dir.try_exists().map_err(|e| e.to_string())? {
            continue;
        }
        reject_path_escape(&dir.to_string_lossy())?;
        validate_owned_task_directory(&dir)?;
        // 工作根目录或其上级在下载后可能被替换为指向别处的联接。
        for ancestor in dir.ancestors().skip(2) {
            if is_link_metadata(&fs::symlink_metadata(ancestor).map_err(|e| e.to_string())?) {
                return Err("拒绝通过重解析路径清理下载缓存".into());
            }
        }
        let marker = dir.join("published.path");
        if marker.try_exists().map_err(|e| e.to_string())? {
            if is_link_metadata(&fs::symlink_metadata(&marker).map_err(|e| e.to_string())?) {
                return Err("拒绝读取重解析路径中的成品记录".into());
            }
            let saved = fs::read_to_string(marker).map_err(|e| e.to_string())?;
            protected.extend(
                logical_canonical(Path::new(saved.trim()))
                    .ancestors()
                    .map(Path::to_owned),
            );
        }
        dirs.push(dir);
    }
    if dirs
        .iter()
        .any(|dir| protected.contains(&logical_canonical(dir)))
    {
        return Err("任务目录中有成品或源文件，保留缓存".into());
    }
    for dir in dirs {
        clean_directory(&dir, "")?;
        let _ = fs::remove_dir(dir.parent().unwrap());
    }
    Ok(())
}

fn numeric_pair(value: &str, separator: char) -> bool {
    value.split_once(separator).is_some_and(|(first, second)| {
        [first, second]
            .iter()
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn update_artifact(version: &str, name: &str) -> bool {
    let stem = format!("HLSDownloader-{version}-Windows-x64");
    matches!(
        name,
        "download.control"
            | "download-progress.json"
            | "download-progress.json.tmp"
            | "download-progress.response.json"
            | "vcruntime140.dll"
    ) || name == format!("{stem}.exe")
        || name == format!("{stem}.install.log")
        || name
            .strip_prefix(&format!("{stem}.exe."))
            .and_then(|s| s.strip_suffix(".part"))
            .is_some_and(|s| numeric_pair(s, '.'))
        || name
            .strip_prefix(&format!("HLSDownloaderUpdater-{version}-"))
            .and_then(|s| s.strip_suffix(".exe"))
            .is_some_and(|s| numeric_pair(s, '-'))
}

fn clean_directory(dir: &Path, kind: &str) -> Result<(), String> {
    for file in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = file.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if is_link_metadata(&meta) {
            continue;
        }
        if meta.is_dir() {
            let child = match (kind, name) {
                (
                    "",
                    "audio" | "segments" | "subs" | "live-subtitles" | "audio_state"
                    | "video_state" | "playback-ready",
                )
                | ("audio", "segments" | "playback-ready") => name,
                ("subs" | "live-subtitles", _) => "subtitle-cache",
                ("updates", _)
                    if name.split('.').count() == 3
                        && name.split('.').all(|part| {
                            !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
                        }) =>
                {
                    "update-version"
                }
                _ => continue,
            };
            clean_directory(&path, child)?;
            continue;
        }
        let partial = name.strip_prefix('.').and_then(|s| s.strip_suffix(".part"));
        let generated = match kind {
            "browser-exports" => hls_client::profile_paths::browser_export_id(name).is_some(),
            "updates" => matches!(
                name,
                "last-install-result.json"
                    | "last-install-result.json.lock"
                    | "last-install-result.json.part"
            ),
            "update-version" => update_artifact(&dir.file_name().unwrap().to_string_lossy(), name),
            "playback-ready" => matches!(name, "index.tsv" | ".index.tsv.tmp"),
            "segments" | "subtitle-cache" => {
                let name = partial.unwrap_or(name);
                name.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !ext.is_empty()
                        && ext.len() <= 12
                        && ext.bytes().all(|c| c.is_ascii_alphanumeric())
                        && ((stem.len() >= 6 && stem.bytes().all(|c| c.is_ascii_digit()))
                            || stem.strip_prefix("init-").is_some_and(|hash| {
                                hash.len() == 16 && hash.bytes().all(|c| c.is_ascii_hexdigit())
                            }))
                }) || (kind == "subtitle-cache"
                    && matches!(
                        name,
                        "init.bin" | "converted.vtt" | "subtitle.mp4" | "subtitle.ffmpeg.log"
                    ))
            }
            "subs" => matches!(
                path.extension().and_then(|v| v.to_str()),
                Some("vtt" | "srt" | "ttml")
            ),
            "live-subtitles" => false,
            _ => {
                is_generated_artifact(name)
                    || partial.is_some_and(|file| {
                        (file.starts_with("seg-") || file == "init.mp4")
                            && is_generated_artifact(file)
                    })
                    || (kind == "audio"
                        && matches!(
                            name,
                            "merged.mka"
                                | "merged.m4a"
                                | "preview-audio.m3u8"
                                | ".preview-audio.m3u8.tmp"
                        ))
                    || name
                        .strip_prefix(".hls-concat-")
                        .and_then(|s| s.strip_suffix(".tmp"))
                        .is_some_and(|s| numeric_pair(s, '-'))
                    || matches!(
                        name,
                        "control"
                            | ".live_subtitles.json.tmp"
                            | "progress.json"
                            | "progress.json.tmp"
                            | "published.path"
                            | "payload.ftp-state.json"
                            | "payload.ftp-state.json.tmp"
                            | "payload.ftp-ranges.json"
                            | "payload.ftp-ranges.json.tmp"
                            | "sftp-resume.json.tmp"
                            | "track.sha256"
                    )
            }
        };
        if generated {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
    }
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_update_cache_respects_version_and_unrelated_files() {
        let root = tempfile::tempdir().unwrap();
        let updates = root.path().join("updates");
        let dir = updates.join("11.0.3");
        fs::create_dir_all(&dir).unwrap();
        let generated = [
            "HLSDownloader-11.0.3-Windows-x64.exe",
            "HLSDownloader-11.0.3-Windows-x64.exe.10.2.part",
            "HLSDownloaderUpdater-11.0.3-123-0.exe",
            "download.control",
            "../last-install-result.json",
        ];
        let preserved = [
            "HLSDownloader-11.0.2-Windows-x64.exe",
            "notes.txt",
            "other.part",
        ];
        for name in generated.iter().chain(&preserved) {
            fs::write(dir.join(name), b"fixture").unwrap();
        }
        clean_directory(&updates, "updates").unwrap();
        assert!(generated.iter().all(|name| !dir.join(name).exists()));
        assert!(preserved.iter().all(|name| dir.join(name).is_file()));
    }

    #[test]
    fn uninstall_only_removes_recorded_cache_and_never_reuses_leftovers() {
        let root = std::env::temp_dir().join(format!("hls-uninstall-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let db = root.join("data.db");
        let work = root.join("custom");
        let dir = work.join(".hls-tasks/task-1");
        let spec = TaskSpec {
            url: "https://example.test/file.zip".into(),
            filename: "file.zip".into(),
            download_dir: root.to_string_lossy().into_owned(),
            work_dir: work.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut core = PersistentCore::open(&db).unwrap();
        core.handle(CoreCommand::CreateTask { spec: spec.clone() })
            .unwrap();
        drop(core);
        for folder in ["segments", "audio", "playback-ready"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        fs::create_dir_all(work.join(".hls-tasks/task-2")).unwrap();
        let generated = [
            "control",
            "payload.downloading",
            "segments/000001.ts",
            "segments/.000002.ts.part",
            ".seg-0001.m4s.part",
            "playback-ready/index.tsv",
            "audio/merged.mka",
            "audio/preview-audio.m3u8",
            "payload.ftp-ranges.json",
        ];
        let preserve = [
            "segments/user.txt",
            "../task-2/control",
            "playback-ready/notes.txt",
            "segments/.user.ts.part",
        ];
        for name in generated.iter().chain(&preserve) {
            fs::write(dir.join(name), b"keep").unwrap();
        }
        fs::write(root.join("file.zip"), b"complete").unwrap();
        fs::write(
            dir.join("published.path"),
            dir.join("payload.downloading").to_string_lossy().as_bytes(),
        )
        .unwrap();
        assert!(cleanup_database_cache(&db).is_err());
        assert!(dir.join("payload.downloading").is_file());
        fs::remove_file(dir.join("published.path")).unwrap();
        cleanup_database_cache(&db).unwrap();
        for name in generated {
            assert!(!dir.join(name).exists());
        }
        for name in preserve {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"keep");
        }
        assert_eq!(fs::read(root.join("file.zip")).unwrap(), b"complete");
        let mut fresh = PersistentCore::in_memory().unwrap();
        fresh.handle(CoreCommand::CreateTask { spec }).unwrap();
        assert_eq!(fresh.tasks()[0].task_id, "task-3");
        fs::remove_dir_all(root).unwrap();
    }
}
