use crate::{ResourceKind, TaskSnapshot, TaskSpec, TorrentFileSelection, DEFAULT_QUEUE_ID};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

const MAX_IMPORT_BYTES: u64 = 1024 * 1024;
const MAX_IMPORT_TASKS: usize = 1_000;
const MAX_EXPORT_BYTES: usize = 2 * 1024 * 1024;

fn redact_export_url(url: &str) -> String {
    let trimmed = url.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let rest = &trimmed[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return trimmed.to_string();
    };
    let userinfo = &authority[..at];
    let host_port = &authority[at + 1..];
    let tail = &rest[authority_end..];
    let scheme = &trimmed[..scheme_end];
    if let Some((user, _)) = userinfo.split_once(':') {
        if user.is_empty() {
            format!("{scheme}://{host_port}{tail}")
        } else {
            format!("{scheme}://{user}@{host_port}{tail}")
        }
    } else {
        trimmed.to_string()
    }
}

#[derive(Serialize, Deserialize)]
struct ExportDocument {
    schema: String,
    #[serde(default)]
    product_version: String,
    tasks: Vec<ExportTask>,
}

#[derive(Serialize, Deserialize)]
struct ExportTask {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    audio_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source_page_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    torrent_selection: Vec<TorrentFileSelection>,
    #[serde(default, deserialize_with = "deserialize_resource_kind")]
    resource_kind: Option<ResourceKind>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    downloaded_bytes: u64,
    #[serde(default)]
    total_bytes: Option<u64>,
    #[serde(default = "default_request_method")]
    request_method: String,
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    speed_limit_kib: u32,
    #[serde(default)]
    expected_checksum: String,
    #[serde(default)]
    max_workers: u32,
    #[serde(default)]
    mirrors: Vec<String>,
    #[serde(default)]
    scheduled_start_at: String,
    #[serde(default)]
    scheduled_stop_at: String,
    #[serde(default)]
    queue_id: String,
}

fn deserialize_resource_kind<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ResourceKind>, D::Error> {
    ResourceKind::deserialize(deserializer).map(Some)
}

fn default_request_method() -> String {
    "GET".into()
}

impl From<&TaskSnapshot> for ExportTask {
    fn from(task: &TaskSnapshot) -> Self {
        Self {
            id: task.task_id.clone(),
            title: task.title.clone(),
            filename: task.filename.clone(),
            url: redact_export_url(&task.url),
            audio_url: String::new(),
            source_page_url: String::new(),
            torrent_selection: Vec::new(),
            resource_kind: Some(task.resource_kind),
            status: task.status.clone(),
            downloaded_bytes: task.downloaded_bytes,
            total_bytes: task.total_bytes,
            request_method: task.request_method.clone(),
            download_dir: task.download_dir.clone(),
            speed_limit_kib: task.speed_limit_kib,
            expected_checksum: task.expected_checksum.clone(),
            max_workers: task.max_workers,
            mirrors: task
                .mirrors
                .iter()
                .map(|url| redact_export_url(url))
                .collect(),
            scheduled_start_at: task.scheduled_start_at.clone(),
            scheduled_stop_at: task.scheduled_stop_at.clone(),
            queue_id: task.queue_id.clone(),
        }
    }
}

pub fn import_tasks_from_source(source: &str) -> Result<Option<Vec<TaskSpec>>, String> {
    let Some(path) = crate::link_file::local_source_path(source) else {
        return Ok(None);
    };
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("json"))
    {
        return Ok(None);
    }
    Ok(Some(import_tasks_from_path(&path)?))
}

fn import_tasks_from_path(path: &Path) -> Result<Vec<TaskSpec>, String> {
    let metadata = fs::metadata(path).map_err(|error| format!("读取任务列表失败: {error}"))?;
    if metadata.len() == 0 || metadata.len() > MAX_IMPORT_BYTES {
        return Err("任务 JSON 为空或超过 1 MiB".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(MAX_IMPORT_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("读取任务列表失败: {error}"))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err("任务 JSON 为空或超过 1 MiB".into());
    }
    let text = std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
        .map_err(|_| "任务 JSON 必须使用 UTF-8 编码".to_string())?;
    import_tasks(text)
}

pub fn import_tasks(text: &str) -> Result<Vec<TaskSpec>, String> {
    if text.is_empty() || text.len() as u64 > MAX_IMPORT_BYTES {
        return Err("任务 JSON 为空或超过 1 MiB".into());
    }
    let document: ExportDocument =
        serde_json::from_str(text).map_err(|error| format!("任务 JSON 格式无效: {error}"))?;
    if document.schema != "hls-downloader.tasks.v1" {
        return Err("任务 JSON 架构不受支持".into());
    }
    if document.tasks.is_empty() || document.tasks.len() > MAX_IMPORT_TASKS {
        return Err(format!("任务 JSON 必须包含 1 到 {MAX_IMPORT_TASKS} 个任务"));
    }
    document
        .tasks
        .into_iter()
        .map(|task| {
            crate::download_worker::validate_filename(&task.filename)?;
            if task.request_method.trim().eq_ignore_ascii_case("POST") {
                return Err(
                    "任务列表不包含 POST 请求正文，无法安全重建；请从浏览器或 cURL 重新导入该请求"
                        .into(),
                );
            }
            let url = task.url.trim();
            if !crate::http_engine::remote_resource_url_allowed(url) {
                return Err("任务 JSON 包含不受支持的链接".to_string());
            }
            let url = url.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
            let audio_url = task.audio_url.trim().to_string();
            if !audio_url.is_empty() && !crate::http_engine::http_fetch_url_allowed(&audio_url) {
                return Err("任务 JSON 包含不受支持的音轨链接".to_string());
            }
            if task.mirrors.len() > 16
                || task
                    .mirrors
                    .iter()
                    .any(|mirror| !crate::http_engine::remote_resource_url_allowed(mirror))
            {
                return Err("任务 JSON 包含无效或过多的镜像".to_string());
            }
            let resource_kind = task
                .resource_kind
                .unwrap_or_else(|| crate::classify_url(url));
            Ok(TaskSpec {
                url: url.to_string(),
                audio_url,
                source_page_url: crate::motw::redact_url(&task.source_page_url),
                torrent_selection: task.torrent_selection,
                resource_kind,
                title: task.title,
                filename: task.filename,
                download_dir: task.download_dir,
                request_method: crate::http_engine::sanitize_http_method(&task.request_method),
                concurrency: task.max_workers.min(128),
                checksum: (!task.expected_checksum.trim().is_empty())
                    .then_some(task.expected_checksum),
                expected_size: task.total_bytes.filter(|size| *size > 0),
                mirrors: task.mirrors,
                speed_limit_kib: task.speed_limit_kib.min(1_048_576),
                scheduled_start_at: task.scheduled_start_at,
                scheduled_stop_at: task.scheduled_stop_at,
                queue_id: if task.queue_id.trim().is_empty() {
                    DEFAULT_QUEUE_ID.into()
                } else {
                    task.queue_id
                },
                ..TaskSpec::default()
            })
        })
        .collect()
}

pub fn export_tasks(
    tasks: &[TaskSnapshot],
    task_ids: &[String],
    requested_format: &str,
) -> Result<(String, String, usize), String> {
    export_tasks_with_media(tasks, task_ids, requested_format, HashMap::new())
}

pub(crate) fn export_tasks_with_media(
    tasks: &[TaskSnapshot],
    task_ids: &[String],
    requested_format: &str,
    mut media: HashMap<String, (String, Vec<TorrentFileSelection>)>,
) -> Result<(String, String, usize), String> {
    let selected: HashSet<&str> = task_ids.iter().map(String::as_str).collect();
    let mut tasks: Vec<&TaskSnapshot> = tasks
        .iter()
        .filter(|task| selected.is_empty() || selected.contains(task.task_id.as_str()))
        .collect();
    tasks.sort_by(|left, right| {
        (left.queue_index, left.task_id.as_str()).cmp(&(right.queue_index, right.task_id.as_str()))
    });
    if tasks.is_empty() {
        return Err("没有可导出的任务".into());
    }

    let format = match requested_format.trim().to_ascii_lowercase().as_str() {
        "json" => "json",
        "csv" => "csv",
        "txt" | "urls" => "urls",
        _ => return Err("导出格式仅支持 JSON、CSV 或 URL 列表".into()),
    };
    let count = tasks.len();
    if format == "json" && count > MAX_IMPORT_TASKS {
        return Err(format!(
            "JSON 一次最多导出 {MAX_IMPORT_TASKS} 项任务，请分批选择后导出"
        ));
    }
    if matches!(format, "json" | "urls") {
        let label = if format == "json" {
            "JSON"
        } else {
            "URL 列表"
        };
        if tasks
            .iter()
            .any(|task| task.request_method.eq_ignore_ascii_case("POST"))
        {
            return Err(format!(
                "选中任务包含 POST 请求，{label} 不保存请求正文；请排除这些任务，或导出 CSV 作为记录"
            ));
        }
        if let Some(task) = tasks
            .iter()
            .find(|task| !crate::http_engine::remote_resource_url_allowed(&task.url))
        {
            return Err(format!(
                "任务 {} 没有可重新下载的远程链接；请排除该任务后导出 {label}，或选择 CSV 保存记录",
                task.task_id
            ));
        }
    }
    let data = match format {
        "json" => serde_json::to_string_pretty(&ExportDocument {
            schema: "hls-downloader.tasks.v1".into(),
            product_version: env!("CARGO_PKG_VERSION").into(),
            tasks: tasks
                .into_iter()
                .map(|task| {
                    let mut entry = ExportTask::from(task);
                    if let Some((audio_url, torrent_selection)) = media.remove(&task.task_id) {
                        entry.audio_url = redact_export_url(&audio_url);
                        if !audio_url.is_empty() {
                            entry.source_page_url = crate::motw::redact_url(&task.source_page_url);
                        }
                        entry.torrent_selection = torrent_selection;
                    }
                    entry
                })
                .collect(),
        })
        .map_err(|error| format!("任务序列化失败: {error}"))?,
        "csv" => export_csv(&tasks),
        _ => tasks
            .iter()
            .map(|task| redact_export_url(&task.url))
            .filter(|url| !url.is_empty())
            .collect::<Vec<_>>()
            .join("\r\n"),
    };
    if format == "json" && data.len() as u64 > MAX_IMPORT_BYTES {
        return Err("任务 JSON 超过 1 MiB，请分批选择后导出".into());
    }
    if format == "urls" {
        if data.len() as u64 > crate::link_file::MAX_LINK_FILE_BYTES {
            return Err("URL 列表超过 256 KiB，请分批选择后导出".into());
        }
        if data.lines().collect::<HashSet<_>>().len() > crate::link_file::MAX_TEXT_URLS {
            return Err(format!(
                "URL 列表一次最多导出 {} 个不同链接，请分批选择后导出",
                crate::link_file::MAX_TEXT_URLS
            ));
        }
    }
    if data.len() > MAX_EXPORT_BYTES {
        return Err("导出内容超过 2 MiB，请分批选择后导出".into());
    }
    Ok((format.into(), data, count))
}

fn export_csv(tasks: &[&TaskSnapshot]) -> String {
    let mut lines = vec!["id,filename,title,status,resource_kind,url,downloaded_bytes,total_bytes,request_method,download_dir,speed_limit_kib,expected_checksum,max_workers,mirrors,scheduled_start_at,scheduled_stop_at".to_string()];
    lines.extend(tasks.iter().map(|task| {
        [
            task.task_id.clone(),
            task.filename.clone(),
            task.title.clone(),
            task.status.clone(),
            serde_json::to_value(task.resource_kind)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_else(|| "file".into()),
            redact_export_url(&task.url),
            task.downloaded_bytes.to_string(),
            task.total_bytes
                .map(|value| value.to_string())
                .unwrap_or_default(),
            task.request_method.clone(),
            task.download_dir.clone(),
            task.speed_limit_kib.to_string(),
            task.expected_checksum.clone(),
            task.max_workers.to_string(),
            task.mirrors
                .iter()
                .map(|url| redact_export_url(url))
                .collect::<Vec<_>>()
                .join("|"),
            task.scheduled_start_at.clone(),
            task.scheduled_stop_at.clone(),
        ]
        .into_iter()
        .map(csv_cell)
        .collect::<Vec<_>>()
        .join(",")
    }));
    lines.join("\r\n")
}

fn csv_cell(mut value: String) -> String {
    if value
        .chars()
        .next()
        .is_some_and(|ch| matches!(ch, '=' | '+' | '-' | '@' | '\t' | '\r' | '\n'))
    {
        value.insert(0, '\'');
    }
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, queue_index: i64, filename: &str, url: &str) -> TaskSnapshot {
        TaskSnapshot {
            task_id: id.into(),
            queue_index,
            filename: filename.into(),
            title: filename.into(),
            url: url.into(),
            status: "paused".into(),
            ..TaskSnapshot::default()
        }
    }

    #[test]
    fn export_strips_authority_passwords_from_primary_and_mirror_urls() {
        let mut source = task("one", 0, "file.bin", "ftp://user:secret@host.test/a");
        source.mirrors = vec!["https://:secret@mirror.test/a".into()];
        for format in ["urls", "json", "csv"] {
            let (_, data, _) = export_tasks(std::slice::from_ref(&source), &[], format).unwrap();
            assert!(!data.contains("secret"));
            assert!(data.contains("ftp://user@host.test/a"));
        }
    }

    #[test]
    fn json_export_is_stable_filtered_and_excludes_runtime_logs() {
        let mut later = task("later", 2, "later.bin", "https://example.test/later");
        later.log_tail = vec!["private runtime detail".into()];
        let earlier = task("earlier", 1, "earlier.bin", "https://example.test/earlier");
        let (_, data, count) =
            export_tasks(&[later, earlier], &["earlier".into()], "json").unwrap();
        assert_eq!(count, 1);
        assert!(data.contains("hls-downloader.tasks.v1"));
        assert!(data.contains("earlier.bin"));
        assert!(!data.contains("later.bin"));
        assert!(!data.contains("log_tail"));
    }

    #[test]
    fn csv_quotes_hostile_cells_and_url_export_uses_queue_order() {
        let later = task(
            "later",
            2,
            "quote\"and,comma.bin",
            "https://example.test/later",
        );
        let earlier = task("earlier", 1, "earlier.bin", "https://example.test/earlier");
        let (_, csv, _) = export_tasks(&[later.clone(), earlier.clone()], &[], "csv").unwrap();
        assert!(csv.contains("\"quote\"\"and,comma.bin\""));
        let (format, urls, count) = export_tasks(&[later, earlier], &[], "txt").unwrap();
        assert_eq!(format, "urls");
        assert_eq!(count, 2);
        assert_eq!(
            urls,
            "https://example.test/earlier\r\nhttps://example.test/later"
        );
    }

    #[test]
    fn csv_neutralizes_spreadsheet_formula_cells() {
        assert_eq!(csv_cell("=2+2".into()), "\"'=2+2\"");
        assert_eq!(csv_cell("+SUM(1,1)".into()), "\"'+SUM(1,1)\"");
        assert_eq!(csv_cell("-1+2".into()), "\"'-1+2\"");
        assert_eq!(csv_cell("@SUM(A1:A2)".into()), "\"'@SUM(A1:A2)\"");
        assert_eq!(csv_cell("\t=2+2".into()), "\"'\t=2+2\"");
        assert_eq!(csv_cell("\r=2+2".into()), "\"'\r=2+2\"");
        assert_eq!(csv_cell("\n=2+2".into()), "\"'\n=2+2\"");
        assert_eq!(csv_cell("safe".into()), "\"safe\"");
    }

    #[test]
    fn export_rejects_unknown_formats_and_empty_selection() {
        assert!(export_tasks(
            &[task("one", 0, "one.bin", "https://example.test/one")],
            &[],
            "xml"
        )
        .is_err());
        assert!(export_tasks(&[], &[], "json").is_err());
    }

    #[test]
    fn exported_json_imports_task_configuration_without_runtime_state() {
        let mut source = task("one", 0, "video.mp4", "https://cdn.test/video.mp4");
        source.download_dir = "downloads".into();
        source.speed_limit_kib = 512;
        source.max_workers = 6;
        source.expected_checksum = "sha256:abc".into();
        source.mirrors = vec!["https://mirror.test/video.mp4".into()];
        source.scheduled_start_at = "22:30".into();
        source.queue_id = "default".into();
        let (_, data, _) = export_tasks(&[source], &[], "json").unwrap();

        let imported = import_tasks(&data).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].url, "https://cdn.test/video.mp4");
        assert_eq!(imported[0].filename, "video.mp4");
        assert_eq!(imported[0].concurrency, 6);
        assert_eq!(imported[0].speed_limit_kib, 512);
        assert_eq!(imported[0].checksum.as_deref(), Some("sha256:abc"));
        assert_eq!(imported[0].mirrors, vec!["https://mirror.test/video.mp4"]);
        assert_eq!(imported[0].scheduled_start_at, "22:30");
        assert!(imported[0].credential_ref.is_none());
        assert!(imported[0].replay_context_ref.is_none());
    }

    #[test]
    fn imports_reject_oversized_filenames_before_returning_any_tasks() {
        for filename in ["测".repeat(256), "😀".repeat(128)] {
            let (_, data, _) = export_tasks(
                &[
                    task("one", 0, "valid.bin", "https://example.test/one"),
                    task("two", 1, &filename, "https://example.test/two"),
                ],
                &[],
                "json",
            )
            .unwrap();
            assert!(import_tasks(&data)
                .unwrap_err()
                .contains("255 个 UTF-16 单位"));
        }
    }

    #[test]
    fn exported_large_task_list_can_be_reimported() {
        let tasks: Vec<_> = (0..1_000)
            .map(|index| {
                task(
                    &index.to_string(),
                    index,
                    "file.bin",
                    &format!("https://cdn.test/{index}"),
                )
            })
            .collect();
        for format in ["json", "txt", "urls"] {
            let (_, data, count) = export_tasks(&tasks, &[], format).unwrap();
            let urls = if format == "json" {
                import_tasks(&data)
                    .unwrap()
                    .into_iter()
                    .map(|task| task.url)
                    .collect()
            } else {
                crate::link_file::extract_download_urls(&data, format).unwrap()
            };
            assert_eq!(urls.len(), count);
            assert_eq!(urls.last().unwrap(), "https://cdn.test/999");
        }
    }

    #[test]
    fn oversized_export_is_rejected_before_creating_an_unusable_backup() {
        let mut source = task("one", 0, "one.bin", "https://cdn.test/one");
        source.title = "x".repeat(MAX_IMPORT_BYTES as usize);
        assert!(export_tasks(&[source], &[], "json").is_err());
        let prefix = "https://cdn.test/file?signature=";
        let url = format!(
            "{prefix}{}",
            "x".repeat(crate::link_file::MAX_LINK_FILE_BYTES as usize - prefix.len())
        );
        let mut source = task("one", 0, "one.bin", &url);
        assert!(export_tasks(std::slice::from_ref(&source), &[], "txt").is_ok());
        source.url.push('x');
        assert!(export_tasks(&[source], &[], "urls")
            .unwrap_err()
            .contains("256 KiB"));
    }

    #[test]
    fn oversized_task_count_is_rejected_by_export_and_import() {
        let tasks: Vec<_> = (0..=MAX_IMPORT_TASKS)
            .map(|index| {
                task(
                    &index.to_string(),
                    index as i64,
                    "file.bin",
                    &format!("https://cdn.test/{index}"),
                )
            })
            .collect();
        assert!(export_tasks(&tasks, &[], "json").is_err());
        let data = serde_json::json!({"schema":"hls-downloader.tasks.v1", "tasks":
            tasks.iter().map(ExportTask::from).collect::<Vec<_>>()
        })
        .to_string();
        assert!(import_tasks(&data).is_err());
        for format in ["txt", "urls"] {
            assert!(export_tasks(&tasks, &[], format)
                .unwrap_err()
                .contains("不同链接"));
        }
        let repeated = vec![task("one", 0, "one.bin", "https://cdn.test/one"); 1_001];
        assert!(export_tasks(&repeated, &[], "urls").is_ok());
    }

    #[test]
    fn task_import_rejects_foreign_schema_and_unsafe_urls() {
        assert!(import_tasks(r#"{"schema":"other","tasks":[{}]}"#).is_err());
        assert!(import_tasks(
            r#"{"schema":"hls-downloader.tasks.v1","tasks":[{"url":"file:///secret"}]}"#
        )
        .is_err());
        assert!(import_tasks(
            r#"{"schema":"hls-downloader.tasks.v1","tasks":[{"url":"https://cdn.test/video.mpd","resource_kind":null}]}"#
        )
        .is_err());
        for bad_audio in ["file:///secret.m4a", "ftp://cdn.test/audio.m4a"] {
            let payload = serde_json::json!({
                "schema": "hls-downloader.tasks.v1",
                "tasks": [{"url": "https://cdn.test/video.mp4", "audio_url": bad_audio}]
            })
            .to_string();
            assert!(import_tasks(&payload).is_err(), "{bad_audio}");
        }
    }

    #[test]
    fn mixed_local_and_remote_tasks_cannot_produce_an_unusable_export() {
        for url in [
            r"C:\downloads\demo.torrent",
            "blob:https://example.test/local",
        ] {
            let tasks = [
                task("remote", 0, "photo.jpg", "https://example.test/photo.jpg"),
                task("local", 1, "demo", url),
            ];
            for format in ["json", "txt", "urls"] {
                assert!(
                    export_tasks(&tasks, &[], format)
                        .unwrap_err()
                        .contains("local"),
                    "{format} / {url}"
                );
            }
            assert_eq!(export_tasks(&tasks, &[], "csv").unwrap().2, 2);
            let (_, data, _) = export_tasks(&tasks, &["remote".into()], "json").unwrap();
            assert_eq!(import_tasks(&data).unwrap()[0].filename, "photo.jpg");
            let (_, urls, _) = export_tasks(&tasks, &["remote".into()], "urls").unwrap();
            assert_eq!(
                crate::link_file::extract_download_urls(&urls, "urls").unwrap(),
                vec!["https://example.test/photo.jpg".to_string()]
            );
        }
    }

    #[test]
    fn task_lists_do_not_replay_requests_without_their_body() {
        let mut source = task("post", 0, "report.bin", "https://cdn.test/report");
        source.request_method = "POST".into();
        for format in ["json", "txt", "urls"] {
            assert!(
                export_tasks(std::slice::from_ref(&source), &[], format)
                    .unwrap_err()
                    .contains("POST"),
                "{format}"
            );
        }
        assert_eq!(export_tasks(&[source], &[], "csv").unwrap().2, 1);
        let error = import_tasks(
            r#"{"schema":"hls-downloader.tasks.v1","tasks":[{"url":"https://cdn.test/report","request_method":"POST"}]}"#,
        ).unwrap_err();
        assert!(error.contains("POST"));
    }
}
