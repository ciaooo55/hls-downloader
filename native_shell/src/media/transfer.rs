//! Shared media segment transport and retry classification.

use crate::http_engine::{
    copy_hls_body, extract_http_status, retryable_http_status, EngineError, Job, MediaTransferError,
};
use std::collections::HashMap;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

pub(super) fn is_retryable_segment_error(error: &MediaTransferError) -> bool {
    match error {
        MediaTransferError::Output(_) => false,
        MediaTransferError::Transfer(error) => {
            if matches!(
                error,
                EngineError::Pause | EngineError::Cancel | EngineError::RangeUnsupported(_)
            ) {
                return false;
            }
            let message = error.to_string();
            !extract_http_status(&message).is_some_and(|status| !retryable_http_status(status))
        }
    }
}

/// A live segment failure the recording can leave as a gap: the server
/// answered with an HTTP error (the window slid, the edge is not ready) or the
/// transport kept failing. Control words, disk errors and policy refusals
/// still stop the task.
pub(super) fn is_live_gap_error(error: &MediaTransferError) -> bool {
    match error {
        MediaTransferError::Output(_) => false,
        MediaTransferError::Transfer(EngineError::Pause | EngineError::Cancel) => false,
        MediaTransferError::Transfer(error) => {
            let message = error.to_string();
            extract_http_status(&message).is_some() || is_retryable_live_manifest_error(&message)
        }
    }
}

pub(super) fn is_retryable_live_manifest_error(error: &str) -> bool {
    if matches!(error, "paused" | "canceled" | "finish") {
        return false;
    }
    let lower = error.to_ascii_lowercase();
    if error.contains("允许的域名")
        || error.contains("白名单")
        || error.contains("未配置代理")
        || error.contains("不支持的代理协议")
        || error.contains("不支持 HTTPS 系统代理")
        || error.contains("不支持的系统代理协议")
        || error.contains("尚不支持到 HTTPS 代理")
        || error.contains("代理地址无效")
        || error.contains("代理主机无效")
        || error.contains("代理认证失败")
        || error.contains("拒绝认证方式")
        || error.contains("系统代理解析失败")
        || error.contains("超过长度上限")
        || error.contains("不是 UTF-8")
        || error.contains("不是有效的 M3U8")
        || error.contains("不支持")
        || lower.contains("allowed_hosts")
        || lower.contains("private network")
        || lower.contains("permitted network")
        || lower.contains("punycode")
        || lower.contains("disallowed")
        || lower.contains("local host")
        || lower.contains("not configured")
        || lower.contains("invalid winhttp proxy")
        || lower.contains("invalid proxy")
        || lower.contains("unsupported proxy")
        || lower.contains("url must be http")
        || lower.contains("exceeds")
        || lower.contains("drm")
        || lower.contains("sample-aes")
        || lower.contains("keyformat")
    {
        return false;
    }
    if let Some(status) = extract_http_status(error) {
        return retryable_http_status(status) || (500..=599).contains(&status);
    }
    true
}

/// Downloads one segment into a temporary file and publishes it at `output`.
///
/// With `sync` the payload is flushed to stable storage before the rename
/// (init maps, subtitles, live segments). Without it the data is only handed
/// to the OS; the caller must make the file durable through
/// [`super::checkpoint::sync_segment_files`] before any checkpoint vouches for it (VOD group
/// commit).
#[allow(clippy::too_many_arguments)]
pub(super) fn save_segment(
    url: &str,
    headers: &HashMap<String, String>,
    proxy: &str,
    output: &Path,
    control: &Path,
    byterange: Option<(u64, u64)>,
    encryption: Option<(&[u8], [u8; 16])>,
    sync: bool,
) -> Result<PathBuf, MediaTransferError> {
    match crate::task_control::read_word(control).as_str() {
        "cancel" => return Err(EngineError::Cancel.into()),
        "pause" => return Err(EngineError::Pause.into()),
        _ => {}
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = output
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "媒体分片路径无效"))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(".part");
    let temporary = output.with_file_name(temporary_name);
    let result = (|| {
        let job = Job {
            url: url.to_string(),
            headers: headers.clone(),
            // The media layer owns completion and filenames; no per-response HTTP sidecar.
            output: PathBuf::new(),
            connections: 1,
            chunk_bytes: 64 * 1024,
            total: 0,
            sequential: true,
            resume_from: 0,
            proxy: proxy.to_string(),
            resource_key: url.to_string(),
            etag: String::new(),
            last_modified: String::new(),
            control: control.to_path_buf(),
            progress: PathBuf::new(),
            method: "GET".into(),
            body_path: PathBuf::new(),
            mirrors: Vec::new(),
            replay_json: crate::credentials::scoped_replay_json(),
            curl_body_limit: byterange.map(|(_, length)| length),
            range_stop: None,
            installer_download: false,
            origin_boundary: String::new(),
        };
        let mut writer = BufWriter::with_capacity(1024 * 1024, fs::File::create(&temporary)?);
        if let Some((key, iv)) = encryption {
            let mut cipher = crate::crypto_lite::Aes128CbcWriter::new(&mut writer, key, &iv)?;
            copy_hls_body(&job, byterange, &mut cipher)?;
            cipher.finish()?;
        } else {
            copy_hls_body(&job, byterange, &mut writer)?;
        }
        writer.flush()?;
        if writer.get_ref().metadata()?.len() == 0 {
            return Err(
                std::io::Error::new(std::io::ErrorKind::InvalidData, "媒体分片为空").into(),
            );
        }
        if sync {
            writer.get_ref().sync_data()?;
        }
        drop(writer);
        match crate::task_control::read_word(control).as_str() {
            "pause" => return Err(EngineError::Pause.into()),
            "cancel" => return Err(EngineError::Cancel.into()),
            _ => {}
        }
        crate::atomic_replace::replace_file(&temporary, output)?;
        Ok(output.to_path_buf())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
