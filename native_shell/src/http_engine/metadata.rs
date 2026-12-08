//! Metadata.

use super::*;

pub(crate) struct MetadataResponse {
    pub status: u16,
    pub final_url: String,
    pub body: Vec<u8>,
    pub range: Option<(u64, u64, Option<u64>)>,
    pub etag: String,
    pub last_modified: String,
    pub content_length: Option<u64>,
}

/// Bounded metadata transfer using the normal streaming transports. No curl
/// fallback: that transport may buffer a whole response before returning headers.
pub(crate) fn read_metadata(
    spec: &crate::TaskSpec,
    range: Option<&str>,
    limit: u64,
    origin: Option<&str>,
) -> Result<MetadataResponse, String> {
    let control = crate::net_policy::current_throttle_context()
        .map(|c| c.control)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_default();
    let is_head = spec.request_method.trim().eq_ignore_ascii_case("HEAD");
    let method = if is_head {
        "HEAD".to_string()
    } else {
        sanitize_http_method(&spec.request_method)
    };
    let mut job = Job {
        url: spec.url.clone(),
        headers: spec.headers.clone().into_iter().collect(),
        output: PathBuf::new(),
        connections: 1,
        chunk_bytes: 64 * 1024,
        total: 0,
        sequential: true,
        resume_from: 0,
        proxy: spec.proxy.clone(),
        resource_key: spec.url.clone(),
        etag: spec.etag.clone(),
        last_modified: spec.last_modified.clone(),
        control,
        progress: PathBuf::new(),
        method,
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: String::new(),
        curl_body_limit: Some(limit),
        range_stop: None,
        installer_download: false,
        origin_boundary: spec.origin_boundary.clone(),
    };
    apply_browser_profile(&mut job.headers);
    let fetched = fetch_follow_restricted(&job, range, origin, None).map_err(|e| e.to_string())?;
    if range.is_some() && fetched.status != 206 {
        return Err("远程 ZIP 不支持 Range 或资源已变化，请先完整下载后预览".into());
    }
    let status = fetched.status;
    let content_length = fetched.content_length;
    let etag = fetched.etag.clone();
    let last_modified = fetched.last_modified.clone();
    let parsed_range = fetched
        .content_range
        .as_deref()
        .and_then(parse_content_range);
    if is_head {
        require_response_identity(&job, &fetched).map_err(|e| e.to_string())?;
        return Ok(MetadataResponse {
            status,
            final_url: fetched.final_url,
            body: Vec::new(),
            range: parsed_range,
            etag,
            last_modified,
            content_length,
        });
    }
    if status == 304 {
        require_response_identity(&job, &fetched).map_err(|e| e.to_string())?;
        return Ok(MetadataResponse {
            status,
            final_url: fetched.final_url,
            body: Vec::new(),
            range: None,
            etag,
            last_modified,
            content_length,
        });
    }
    if !matches!(status, 200 | 206) {
        return Ok(MetadataResponse {
            status,
            final_url: fetched.final_url,
            body: Vec::new(),
            range: None,
            etag,
            last_modified,
            content_length,
        });
    }
    if range.is_some() && fetched.content_encoding {
        return Err("metadata range response uses compressed Content-Encoding".into());
    }
    require_response_identity(&job, &fetched).map_err(|e| e.to_string())?;
    if content_length.is_some_and(|n| n > limit) {
        return Err("元数据超过读取上限".into());
    }
    let mut body = Vec::new();
    let expected = content_length;
    let mut reader = fetched.body;
    let mut buffer = [0; 16 * 1024];
    loop {
        check_job_control(&job).map_err(|e| e.to_string())?;
        let want = (limit.saturating_add(1).saturating_sub(body.len() as u64))
            .min(buffer.len() as u64) as usize;
        if want == 0 {
            return Err("元数据超过读取上限".into());
        }
        let n = reader
            .read(&mut buffer[..want])
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        crate::net_policy::consume(n, || check_job_control(&job)).map_err(|e| e.to_string())?;
        body.extend_from_slice(&buffer[..n]);
        if body.len() as u64 > limit {
            return Err("元数据超过读取上限".into());
        }
    }
    if expected.is_some_and(|n| n != body.len() as u64) {
        return Err("元数据响应不完整".into());
    }
    Ok(MetadataResponse {
        status,
        final_url: fetched.final_url,
        body,
        range: parsed_range,
        etag,
        last_modified,
        content_length,
    })
}
