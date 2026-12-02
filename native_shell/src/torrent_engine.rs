//! Magnet / .torrent import. Web seeds use the HTTP engine; watch-folder imports new files.
//!
//! [`TorrentSession`] retains the byte-count API. Core also obtains the metadata
//! used by the built-in transfer so publication never refetches the source.

use crate::http_engine::{run_job, Job};
use crate::{TorrentFileEntry, TorrentFileSelection};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) fn progress_path(output: &Path) -> PathBuf {
    output.with_extension("progress.json")
}

/// Stable BT entry used by Core. Do not call swarm helpers from UI or NM.
pub trait TorrentSession: Send + Sync {
    fn download(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
    ) -> Result<u64, String>;

    fn download_with_options(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
        options: TorrentOptions,
    ) -> Result<u64, String>;

    #[allow(clippy::too_many_arguments)]
    fn download_with_telemetry(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
        options: TorrentOptions,
        reporter: &mut dyn FnMut(TorrentTelemetry),
    ) -> Result<u64, String> {
        let result = self.download_with_options(source, output, control, headers, proxy, options);
        reporter(TorrentTelemetry::default());
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TorrentTelemetry {
    pub peer_count: u32,
    pub seed_count: u32,
    pub uploaded_bytes: u64,
    pub upload_speed_bytes_per_sec: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentOptions {
    /// The built-in client stops immediately after completion and never seeds,
    /// so its effective upload rate is always zero and therefore below this cap.
    pub upload_limit_kib: u64,
    pub max_connections: usize,
    pub enable_dht: bool,
    pub selection_path: PathBuf,
}

impl Default for TorrentOptions {
    fn default() -> Self {
        Self {
            upload_limit_kib: 1024,
            max_connections: 200,
            enable_dht: true,
            selection_path: PathBuf::new(),
        }
    }
}

/// Built-in engine. Keep this as the default until a native BT library lands.
#[derive(Debug, Default, Clone, Copy)]
pub struct BuiltinTorrentEngine;

impl TorrentSession for BuiltinTorrentEngine {
    fn download(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
    ) -> Result<u64, String> {
        download_torrent(source, output, control, headers, proxy)
    }

    fn download_with_options(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
        options: TorrentOptions,
    ) -> Result<u64, String> {
        download_torrent_with_options(source, output, control, headers, proxy, options)
    }

    fn download_with_telemetry(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
        options: TorrentOptions,
        reporter: &mut dyn FnMut(TorrentTelemetry),
    ) -> Result<u64, String> {
        download_torrent_with_telemetry(source, output, control, headers, proxy, options, reporter)
    }
}

impl BuiltinTorrentEngine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn download_for_publication(
        &self,
        source: &str,
        output: &Path,
        control: &Path,
        headers: &std::collections::HashMap<String, String>,
        proxy: &str,
        options: TorrentOptions,
        reporter: &mut dyn FnMut(TorrentTelemetry),
    ) -> Result<TorrentMeta, String> {
        transfer_torrent(source, output, control, headers, proxy, options, reporter)
            .map(|(_, meta)| meta)
    }
}

/// Returns the BT backend Core should use. Swap the type here to change engines.
pub fn torrent_session() -> BuiltinTorrentEngine {
    BuiltinTorrentEngine
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentMeta {
    pub name: String,
    pub magnet: bool,
    pub multi_file: bool,
    pub web_seeds: Vec<String>,
    pub info_hash: String,
    pub announce: Vec<String>,
    pub hint_peers: Vec<String>,
    pub piece_length: u64,
    pub pieces: Vec<[u8; 20]>,
    pub length: u64,
    pub files: Vec<TorrentFileEntry>,
}

pub(crate) fn parse_magnet(uri: &str) -> Result<TorrentMeta, String> {
    parse_magnet_sources(uri).map(|(magnet, _)| magnet)
}

fn parse_magnet_sources(uri: &str) -> Result<(TorrentMeta, Vec<String>), String> {
    let rest = uri
        .strip_prefix("magnet:?")
        .ok_or_else(|| "not a magnet URI".to_string())?;
    let mut name = "torrent".to_string();
    let mut info_hash = String::new();
    let mut web_seeds = Vec::new();
    let mut exact_sources = Vec::new();
    let mut has_topic = false;
    let mut announce = Vec::new();
    let mut hint_peers = Vec::new();
    for pair in rest.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded = url_decode(value);
        match key {
            "dn" => name = decoded,
            "xt" => {
                has_topic = true;
                if decoded.to_ascii_lowercase().starts_with("urn:btih:") {
                    info_hash = decoded[9..].to_string();
                }
            }
            "ws" | "as" => push_http_seed(&mut web_seeds, &decoded),
            "xs" => push_http_seed(&mut exact_sources, &decoded),
            "tr" => announce.push(decoded),
            "x.pe" => hint_peers.push(decoded),
            _ => {}
        }
    }
    // Older HLS links without a topic can use xs as a direct HTTP source.
    // A URL that names a .torrent file can only supply metadata.
    if !has_topic {
        web_seeds.extend(
            exact_sources
                .iter()
                .filter(|url| {
                    !url.split(['?', '#'])
                        .next()
                        .is_some_and(|path| path.to_ascii_lowercase().ends_with(".torrent"))
                })
                .cloned(),
        );
    } else {
        web_seeds.retain(|seed| !exact_sources.contains(seed));
        if info_hash.is_empty() {
            return Err("magnet 缺少支持的 BTIH 主题".into());
        }
    }
    if info_hash.is_empty() && web_seeds.is_empty() && exact_sources.is_empty() {
        return Err("magnet missing info hash and web seed".into());
    }
    Ok((
        TorrentMeta {
            name,
            magnet: true,
            multi_file: false,
            web_seeds,
            info_hash,
            announce,
            hint_peers,
            piece_length: 0,
            pieces: Vec::new(),
            length: 0,
            files: Vec::new(),
        },
        exact_sources,
    ))
}

fn push_http_seed(seeds: &mut Vec<String>, url: &str) {
    if crate::http_engine::http_fetch_url_allowed(url) {
        seeds.push(url.to_string());
    }
}

pub fn parse_torrent_file(bytes: &[u8]) -> Result<TorrentMeta, String> {
    if bytes.len() > MAX_UT_METADATA_BYTES {
        return Err("torrent metadata exceeds byte limit".into());
    }
    let value = bencode::parse(bytes).map_err(|error| error.to_string())?;
    let dict = value
        .as_dict()
        .ok_or_else(|| "torrent is not a dict".to_string())?;
    let info = dict.get(b"info".as_ref()).and_then(BValue::as_dict);
    let name = info
        .and_then(|info| info.get(b"name".as_ref()))
        .and_then(BValue::as_str)
        .unwrap_or("torrent")
        .to_string();
    let mut web_seeds = Vec::new();
    if let Some(list) = dict.get(b"url-list".as_ref()) {
        match list {
            BValue::Bytes(bytes) => {
                if let Ok(url) = std::str::from_utf8(bytes) {
                    push_http_seed(&mut web_seeds, url);
                }
            }
            BValue::List(items) => {
                for item in items {
                    if let Some(url) = item.as_str() {
                        push_http_seed(&mut web_seeds, url);
                    }
                }
            }
            _ => {}
        }
    }
    let mut announce = Vec::new();
    if let Some(url) = dict.get(b"announce".as_ref()).and_then(BValue::as_str) {
        announce.push(url.to_string());
    }
    if let Some(BValue::List(tiers)) = dict.get(b"announce-list".as_ref()) {
        for tier in tiers {
            if let BValue::List(urls) = tier {
                for url in urls {
                    if let Some(value) = url.as_str() {
                        announce.push(value.to_string());
                    }
                }
            }
        }
    }
    let piece_length = info
        .and_then(|info| info.get(b"piece length".as_ref()))
        .and_then(BValue::as_int)
        .unwrap_or(0)
        .max(0) as u64;
    if piece_length > MAX_PIECE_LENGTH {
        return Err(format!(
            "torrent piece length {piece_length} 超过上限 {MAX_PIECE_LENGTH}"
        ));
    }
    let mut pieces = Vec::new();
    if let Some(raw) = info
        .and_then(|info| info.get(b"pieces".as_ref()))
        .and_then(BValue::as_bytes)
    {
        if raw.len() % 20 != 0 {
            return Err("torrent piece hash list is malformed".into());
        }
        for chunk in raw.as_chunks::<20>().0 {
            let mut hash = [0u8; 20];
            hash.copy_from_slice(chunk);
            pieces.push(hash);
        }
    }
    if name.contains('/') || !torrent_path_is_safe(&name) {
        return Err("invalid torrent name".into());
    }
    let files = torrent_files(info)?;
    let length = files
        .iter()
        .try_fold(0u64, |total, file| total.checked_add(file.size))
        .ok_or("torrent total length overflows")?;
    if length == 0 && !pieces.is_empty() {
        return Err("torrent piece hash list exists without payload length".into());
    }
    if length > 0 {
        if piece_length == 0 {
            return Err("torrent piece length is missing".into());
        }
        let expected_pieces = length.div_ceil(piece_length) as usize;
        if pieces.len() != expected_pieces {
            return Err(format!(
                "torrent piece hash count mismatch: expected {expected_pieces}, got {}",
                pieces.len()
            ));
        }
    }
    Ok(TorrentMeta {
        name,
        magnet: false,
        multi_file: info.is_some_and(|info| !info.contains_key(b"length".as_ref())),
        web_seeds,
        info_hash: info_hash_from_torrent(bytes).unwrap_or_default(),
        announce,
        hint_peers: Vec::new(),
        piece_length,
        pieces,
        length,
        files,
    })
}

pub fn probe_torrent_source(
    source: &str,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    enable_dht: bool,
) -> Result<TorrentMeta, String> {
    check_bt_proxy_allowed(proxy)?;
    let source = source.trim();
    if source.starts_with("magnet:") {
        let (mut magnet, exact_sources) = parse_magnet_sources(source)?;
        return match fetch_magnet_metadata(
            &mut magnet,
            &exact_sources,
            headers,
            proxy,
            enable_dht,
            None,
        ) {
            Ok(meta) => Ok(meta),
            Err(error) if is_fatal_bt_error(&error) => Err(error),
            Err(error) if magnet.info_hash.is_empty() && magnet.web_seeds.is_empty() => Err(error),
            Err(_) => Ok(magnet),
        };
    }
    let bytes = read_torrent_bytes(source, headers, proxy, None)?;
    parse_torrent_file(&bytes)
}

fn read_torrent_bytes(
    source: &str,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    control: Option<&Path>,
) -> Result<Vec<u8>, String> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let (status, bytes) = fetch_torrent_http_bytes(
            source,
            headers,
            proxy,
            MAX_UT_METADATA_BYTES as u64,
            control,
            false,
        )?;
        if !matches!(status, 200 | 206) {
            return Err(format!("torrent metadata HTTP {status}"));
        }
        return Ok(bytes);
    }
    let mut bytes = Vec::new();
    fs::File::open(source)
        .map_err(|error| error.to_string())?
        .take(MAX_UT_METADATA_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_UT_METADATA_BYTES {
        return Err("torrent metadata exceeds byte limit".into());
    }
    Ok(bytes)
}

fn torrent_files(
    info: Option<&std::collections::BTreeMap<Vec<u8>, BValue>>,
) -> Result<Vec<TorrentFileEntry>, String> {
    let info = info.ok_or("torrent info dictionary is missing")?;
    if let Some(value) = info.get(b"length".as_ref()) {
        let size = value
            .as_int()
            .filter(|size| *size >= 0)
            .ok_or("invalid torrent file length")? as u64;
        let path = info
            .get(b"name".as_ref())
            .and_then(BValue::as_str)
            .ok_or("torrent file name is missing")?
            .to_string();
        if path.contains('/') || !torrent_path_is_safe(&path) {
            return Err(format!("invalid torrent file name: {path}"));
        }
        return Ok(vec![TorrentFileEntry {
            index: 0,
            path,
            size,
            offset: 0,
        }]);
    }
    let files = info
        .get(b"files".as_ref())
        .and_then(BValue::as_list)
        .ok_or("torrent file list is missing")?;
    if files.is_empty() {
        return Err("torrent file list is empty".into());
    }
    let mut offset = 0u64;
    let mut entries = Vec::with_capacity(files.len());
    let mut paths = BTreeSet::new();
    for (index, file) in files.iter().enumerate() {
        let dict = file.as_dict().ok_or("invalid torrent file entry")?;
        let size = dict
            .get(b"length".as_ref())
            .and_then(BValue::as_int)
            .filter(|size| *size >= 0)
            .ok_or("invalid torrent file length")? as u64;
        let components = dict
            .get(b"path".as_ref())
            .and_then(BValue::as_list)
            .ok_or("torrent file path is missing")?
            .iter()
            .map(|part| {
                part.as_str()
                    .filter(|part| !part.contains('/'))
                    .ok_or("invalid torrent path component")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let path = components.join("/");
        if !torrent_path_is_safe(&path) || !paths.insert(path.to_lowercase()) {
            return Err(format!("invalid or duplicate torrent path: {path}"));
        }
        entries.push(TorrentFileEntry {
            index: index as u32,
            path,
            size,
            offset,
        });
        offset = offset
            .checked_add(size)
            .ok_or("torrent total length overflows")?;
    }
    for path in &paths {
        if path
            .match_indices('/')
            .any(|(end, _)| paths.contains(&path[..end]))
        {
            return Err(format!("torrent path is both file and directory: {path}"));
        }
    }
    Ok(entries)
}

/// Both selection branches must produce ordinary relative Windows components:
/// no drive prefix, alternate data stream, device alias, or normalization escape.
fn torrent_path_is_safe(path: &str) -> bool {
    !path
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
        && !path.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.ends_with([' ', '.'])
                || hls_client::request_validation::reserved_dos_device_name(part)
        })
}

pub fn validate_torrent_selection(
    meta: &TorrentMeta,
    selections: &[TorrentFileSelection],
) -> Result<Vec<TorrentFileSelection>, String> {
    if selections.is_empty() {
        let mut every = Vec::with_capacity(meta.files.len());
        for file in &meta.files {
            if !torrent_path_is_safe(&file.path) {
                return Err(format!("种子文件路径无效: {}", file.path));
            }
            every.push(TorrentFileSelection {
                index: file.index,
                path: file.path.clone(),
                selected: true,
            });
        }
        return Ok(every);
    }
    let mut seen = BTreeSet::new();
    let mut chosen = BTreeSet::new();
    for item in selections {
        if !seen.insert(item.index) {
            return Err("种子文件重复选择".into());
        }
        let Some(file) = meta
            .files
            .get(item.index as usize)
            .filter(|file| file.index == item.index && file.path == item.path)
        else {
            return Err(format!("种子文件不存在: {}", item.path));
        };
        if !torrent_path_is_safe(&item.path) {
            return Err(format!("种子文件路径无效: {}", item.path));
        }
        if item.selected {
            chosen.insert(file.index);
        }
    }
    if chosen.is_empty() {
        return Err("至少选择一个种子文件".into());
    }
    let mut normalized: Vec<_> = meta
        .files
        .iter()
        .map(|file| TorrentFileSelection {
            index: file.index,
            path: file.path.clone(),
            selected: chosen.contains(&file.index),
        })
        .collect();
    normalized.sort_by_key(|item| item.index);
    Ok(normalized)
}

pub(crate) fn publish_torrent_directory(
    payload: &Path,
    destination: &Path,
    control: &Path,
    meta: &TorrentMeta,
    selections: &[TorrentFileSelection],
    skip_existing: bool,
    before_publish: impl FnOnce(&[PathBuf], u64) -> Result<(), String>,
) -> Result<(PathBuf, u64), String> {
    use std::io::{Seek, SeekFrom};
    static PUBLISH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let checked = validate_torrent_selection(meta, selections)?;
    let mut source = fs::File::open(payload).map_err(|error| error.to_string())?;
    let source_length = source.metadata().map_err(|error| error.to_string())?.len();
    let parent = destination.parent().ok_or("种子目标目录缺少父路径")?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage = parent.join(format!(
        ".hls-torrent-publish-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir(&stage).map_err(|error| error.to_string())?;
    let result = (|| {
        let mut total = 0u64;
        let mut staged_files = Vec::new();
        for selection in checked.iter().filter(|item| item.selected) {
            if !control.as_os_str().is_empty() {
                check_torrent_control(control)?;
            }
            let file = meta
                .files
                .get(selection.index as usize)
                .filter(|file| file.index == selection.index && file.path == selection.path)
                .ok_or_else(|| format!("种子文件不存在: {}", selection.path))?;
            if file
                .offset
                .checked_add(file.size)
                .is_none_or(|end| end > source_length)
            {
                return Err(format!("种子临时数据不完整: {}", file.path));
            }
            let target = stage.join(&file.path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            source
                .seek(SeekFrom::Start(file.offset))
                .map_err(|error| error.to_string())?;
            let mut output = fs::File::create_new(&target).map_err(|error| error.to_string())?;
            let mut copied = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            while copied < file.size {
                if !control.as_os_str().is_empty() {
                    check_torrent_control(control)?;
                }
                let amount = (file.size - copied).min(buffer.len() as u64) as usize;
                let read = source
                    .read(&mut buffer[..amount])
                    .map_err(|error| error.to_string())?;
                if read == 0 {
                    break;
                }
                use std::io::Write;
                output
                    .write_all(&buffer[..read])
                    .map_err(|error| error.to_string())?;
                copied += read as u64;
            }
            if copied != file.size {
                return Err(format!("种子临时数据不完整: {}", file.path));
            }
            output.sync_all().map_err(|error| error.to_string())?;
            drop(output);
            staged_files.push(target);
            total += copied;
        }

        // Check the actual selected files before publishing or holding the publication lock.
        before_publish(&staged_files, total)?;
        // Publish the directory as a unit. Never merge into an existing tree:
        // it can contain unrelated user data or links outside the download root.
        let _guard = PUBLISH_LOCK
            .lock()
            .map_err(|_| "BT output publication lock poisoned")?;
        let published = crate::output_path::choose_output_path(
            destination,
            if skip_existing { "skip" } else { "rename" },
        )?;
        if !control.as_os_str().is_empty() {
            check_torrent_control(control)?;
        }
        match fs::symlink_metadata(&published) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
            Ok(_) => return Err(format!("种子目标已存在: {}", published.display())),
        }
        fs::rename(&stage, &published).map_err(|error| format!("发布种子文件夹失败: {error}"))?;
        Ok((published, total))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

pub(crate) fn verify_selected_pieces(
    payload: &Path,
    meta: &TorrentMeta,
    selections: &[TorrentFileSelection],
    control: &Path,
) -> Result<(), String> {
    let selected = validate_torrent_selection(meta, selections)?;
    if meta.length == 0 {
        return Ok(());
    }
    if meta.piece_length == 0 || meta.pieces.len() as u64 != meta.length.div_ceil(meta.piece_length)
    {
        return Err("种子缺少可校验的 Piece 元数据".into());
    }
    let mut file = fs::File::open(payload).map_err(|error| error.to_string())?;
    let mut checked = BTreeSet::new();
    for selection in selected.iter().filter(|item| item.selected) {
        let entry = &meta.files[selection.index as usize];
        if entry.size == 0 {
            continue;
        }
        let first = entry.offset / meta.piece_length;
        let last = (entry.offset + entry.size - 1) / meta.piece_length;
        for index in first..=last {
            if !checked.insert(index) {
                continue;
            }
            check_torrent_control(control)?;
            let start = index * meta.piece_length;
            let len = (meta.length - start).min(meta.piece_length) as usize;
            if !piece_is_complete(&mut file, start, len, &meta.pieces[index as usize]) {
                return Err(format!(
                    "种子文件选择已变化或数据不完整，Piece {index} 需要重新下载"
                ));
            }
        }
    }
    Ok(())
}

pub fn download_torrent(
    spec_url: &str,
    output: &Path,
    control: &Path,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
) -> Result<u64, String> {
    download_torrent_with_options(
        spec_url,
        output,
        control,
        headers,
        proxy,
        TorrentOptions::default(),
    )
}

pub fn download_torrent_with_options(
    spec_url: &str,
    output: &Path,
    control: &Path,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    options: TorrentOptions,
) -> Result<u64, String> {
    download_torrent_with_telemetry(
        spec_url,
        output,
        control,
        headers,
        proxy,
        options,
        &mut |_| {},
    )
}

fn download_torrent_with_telemetry(
    spec_url: &str,
    output: &Path,
    control: &Path,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    options: TorrentOptions,
    reporter: &mut dyn FnMut(TorrentTelemetry),
) -> Result<u64, String> {
    transfer_torrent(spec_url, output, control, headers, proxy, options, reporter)
        .map(|(bytes, _)| bytes)
}

#[allow(clippy::too_many_arguments)]
fn transfer_torrent(
    spec_url: &str,
    output: &Path,
    control: &Path,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    options: TorrentOptions,
    reporter: &mut dyn FnMut(TorrentTelemetry),
) -> Result<(u64, TorrentMeta), String> {
    check_optional_control(Some(control))?;
    check_bt_proxy_allowed(proxy)?;
    let meta = if spec_url.starts_with("magnet:") {
        let (mut magnet, exact_sources) = parse_magnet_sources(spec_url)?;
        match fetch_magnet_metadata(
            &mut magnet,
            &exact_sources,
            headers,
            proxy,
            options.enable_dht,
            Some(control),
        ) {
            Ok(meta) => meta,
            Err(error) if is_fatal_bt_error(&error) => return Err(error),
            Err(error) if !magnet.info_hash.is_empty() || magnet.web_seeds.is_empty() => {
                return Err(error)
            }
            Err(_) => magnet,
        }
    } else if spec_url.ends_with(".torrent") || spec_url.starts_with("http") {
        let bytes = read_torrent_bytes(spec_url, headers, proxy, Some(control))?;
        parse_torrent_file(&bytes)?
    } else {
        return Err("unsupported torrent source".into());
    };
    let http_seeds: Vec<String> = meta
        .web_seeds
        .iter()
        .filter(|url| crate::http_engine::http_fetch_url_allowed(url))
        .cloned()
        .collect();
    if !http_seeds.is_empty() {
        reporter(TorrentTelemetry::default());
        let mut last = "torrent web seed download failed".to_string();
        for seed in http_seeds {
            check_optional_control(Some(control))?;
            let same_origin = same_torrent_origin(spec_url, &seed);
            let seed_headers = headers_for_torrent_aux_url(spec_url, &seed, headers, true);
            let job = Job {
                url: seed,
                headers: seed_headers,
                output: output.to_path_buf(),
                connections: 8,
                chunk_bytes: 8 * 1024 * 1024,
                total: meta.length,
                sequential: true,
                resume_from: 0,
                proxy: proxy.to_string(),
                resource_key: meta.info_hash.clone(),
                etag: String::new(),
                last_modified: String::new(),
                control: control.to_path_buf(),
                progress: progress_path(output),
                method: "GET".into(),
                body_path: PathBuf::new(),
                mirrors: Vec::new(),
                replay_json: String::new(),
                curl_body_limit: None,
                range_stop: None,
                installer_download: false,
                origin_boundary: String::new(),
            };
            let run_result = if same_origin {
                run_job(&job)
            } else {
                crate::with_replay_json("", || run_job(&job))
            };
            last = match run_result {
                Ok(()) => match verify_web_seed_pieces(output, &meta) {
                    Ok(()) => {
                        return fs::metadata(output)
                            .map(|file| (file.len(), meta))
                            .map_err(|error| error.to_string());
                    }
                    Err(error) => error,
                },
                Err(
                    error @ (crate::http_engine::EngineError::Pause
                    | crate::http_engine::EngineError::Cancel),
                ) => return Err(error.to_string()),
                Err(error) => error.to_string(),
            };
        }
        let can_fallback_to_swarm = !meta.pieces.is_empty()
            && meta.piece_length > 0
            && !meta.info_hash.is_empty()
            && (!meta.announce.is_empty() || !meta.hint_peers.is_empty());
        if !can_fallback_to_swarm {
            return Err(last);
        }
    }
    if meta.pieces.is_empty() || meta.piece_length == 0 {
        return Err(format!(
            "种子没有 HTTP web seed 且缺少 piece 元数据（info_hash={}）",
            meta.info_hash
        ));
    }
    download_swarm(&meta, output, control, headers, proxy, options, reporter)
        .map(|bytes| (bytes, meta))
}

#[derive(Default)]
pub struct TorrentWatch {
    seen: BTreeSet<PathBuf>,
}

impl TorrentWatch {
    pub fn scan(&mut self, dir: &Path) -> Result<Vec<PathBuf>, String> {
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut fresh = Vec::new();
        for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
            let path = entry.map_err(|error| error.to_string())?.path();
            let ext = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "torrent" | "magnet" | "url") {
                continue;
            }
            if self.seen.insert(path.clone()) {
                fresh.push(path);
            }
        }
        Ok(fresh)
    }

    pub fn prime(&mut self, dir: &Path) -> Result<(), String> {
        let _ = self.scan(dir)?;
        Ok(())
    }
}

fn same_torrent_origin(source_url: &str, target_url: &str) -> bool {
    if let (Some(source_origin), Some(target_origin)) = (
        crate::http_engine::http_origin(source_url),
        crate::http_engine::http_origin(target_url),
    ) {
        return source_origin == target_origin;
    }
    false
}

fn strip_sensitive_headers(
    headers: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    headers
        .iter()
        .filter(|(key, _)| {
            let lower = key.to_ascii_lowercase();
            !matches!(
                lower.as_str(),
                "cookie" | "authorization" | "proxy-authorization" | "referer" | "origin"
            ) && !lower.contains("token")
                && !lower.contains("secret")
                && !lower.contains("password")
                && !lower.contains("api-key")
                && !lower.contains("apikey")
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn headers_for_torrent_aux_url(
    source_url: &str,
    target_url: &str,
    headers: &std::collections::HashMap<String, String>,
    allow_same_origin: bool,
) -> std::collections::HashMap<String, String> {
    if allow_same_origin && same_torrent_origin(source_url, target_url) {
        return headers.clone();
    }
    strip_sensitive_headers(headers)
}

const CONTROL_POLL_SLICE: Duration = Duration::from_millis(200);

fn check_optional_control(control: Option<&Path>) -> Result<(), String> {
    if let Some(path) = control.filter(|path| !path.as_os_str().is_empty()) {
        check_torrent_control(path)?;
    }
    Ok(())
}

fn is_control_stop(error: &str) -> bool {
    matches!(error, "paused" | "canceled")
}

fn check_bt_proxy_allowed(proxy: &str) -> Result<(), String> {
    if proxy.trim() == crate::net_policy::INVALID_MANUAL_PROXY {
        return Err("手动代理模式未配置代理服务器地址".into());
    }
    Ok(())
}

fn is_fatal_bt_error(error: &str) -> bool {
    is_control_stop(error)
        || [
            "手动代理模式未配置代理服务器地址",
            "代理地址无效",
            "原生代理隧道尚不支持",
            "不支持的代理协议",
            "代理凭据无效",
            "HTTP 代理用户名不能包含冒号",
            "SOCKS5 代理用户名和密码必须各为",
            "SOCKS4 代理不支持密码认证",
            "代理主机或端口无效",
            "代理端口无效",
            "代理主机无效",
            "HTTP 代理认证失败（407）",
            "SOCKS5 代理拒绝认证方式",
            "SOCKS5 代理认证失败",
            "无法启动代理连接：",
            "无法读取种子文件选择配置",
            "种子文件选择配置无效",
            "种子文件路径无效",
            "种子文件重复选择",
            "种子文件不存在",
            "至少选择一个种子文件",
        ]
        .iter()
        .any(|needle| error.contains(needle))
}

fn connect_bt_peer_tcp(
    addr: std::net::SocketAddr,
    proxy: &str,
    control: Option<&Path>,
) -> Result<std::net::TcpStream, String> {
    check_bt_proxy_allowed(proxy)?;
    let target_url = format!("http://{addr}/");
    if let Some(tunnel) =
        crate::proxy_tunnel::Proxy::resolve(proxy, &target_url, || check_optional_control(control))?
    {
        tunnel.connect_blocking(&addr.ip().to_string(), addr.port(), || {
            check_optional_control(control)
        })
    } else {
        std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(8))
            .map_err(|error| error.to_string())
    }
}

fn udp_allowed_under_proxy(
    proxy: &str,
    target_authority: &str,
    control: Option<&Path>,
) -> Result<bool, String> {
    check_bt_proxy_allowed(proxy)?;
    match crate::http_engine::proxy_route(proxy).map_err(|e| e.to_string())? {
        crate::http_engine::ProxyRoute::Direct => Ok(true),
        crate::http_engine::ProxyRoute::Manual(_) => Ok(false),
        crate::http_engine::ProxyRoute::System => Ok(crate::proxy_tunnel::Proxy::resolve(
            proxy,
            &format!("http://{target_authority}/"),
            || check_optional_control(control),
        )?
        .is_none()),
    }
}

fn fetch_torrent_http_bytes(
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    limit: u64,
    control: Option<&Path>,
    strip_replay: bool,
) -> Result<(u16, Vec<u8>), String> {
    check_optional_control(control)?;
    let run = || {
        crate::http_engine::fetch_bytes_limited(url, headers, proxy, limit)
            .map_err(|error| error.to_string())
    };
    let run_with_replay = || {
        if strip_replay {
            crate::with_replay_json("", run)
        } else {
            run()
        }
    };
    if let Some(path) = control.filter(|path| !path.as_os_str().is_empty()) {
        let mut context = crate::net_policy::current_throttle_context().unwrap_or_default();
        context.control = path.to_path_buf();
        crate::net_policy::with_throttle_context(Some(context), run_with_replay)
    } else {
        run_with_replay()
    }
}

fn fetch_exact_source_metadata(
    magnet: &mut TorrentMeta,
    sources: &[String],
    hash: Option<&str>,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    control: Option<&Path>,
) -> Result<Option<TorrentMeta>, String> {
    let aux_headers = strip_sensitive_headers(headers);
    for url in sources {
        check_optional_control(control)?;
        let (status, body) = match fetch_torrent_http_bytes(
            url,
            &aux_headers,
            proxy,
            MAX_UT_METADATA_BYTES as u64,
            control,
            true,
        ) {
            Ok(response) => response,
            Err(error) if is_fatal_bt_error(&error) => return Err(error),
            Err(_) => continue,
        };
        if status != 200 {
            continue;
        }
        let Ok(mut parsed) = parse_torrent_file(&body) else {
            continue;
        };
        magnet.web_seeds.retain(|seed| seed != url);
        if parsed.info_hash.is_empty()
            || hash.is_some_and(|hash| !parsed.info_hash.eq_ignore_ascii_case(hash))
            || parsed.pieces.is_empty()
        {
            continue;
        }
        merge_magnet_hints(&mut parsed, magnet);
        return Ok(Some(parsed));
    }
    Ok(None)
}

fn merge_magnet_hints(parsed: &mut TorrentMeta, magnet: &TorrentMeta) {
    if parsed.name == "torrent" && magnet.name != "torrent" {
        parsed.name = magnet.name.clone();
    }
    for seed in &magnet.web_seeds {
        if !parsed.web_seeds.contains(seed) {
            parsed.web_seeds.push(seed.clone());
        }
    }
    for announce in &magnet.announce {
        if !parsed.announce.contains(announce) {
            parsed.announce.push(announce.clone());
        }
    }
    parsed.hint_peers.extend(magnet.hint_peers.iter().cloned());
}

fn fetch_magnet_metadata(
    magnet: &mut TorrentMeta,
    exact_sources: &[String],
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    enable_dht: bool,
    control: Option<&Path>,
) -> Result<TorrentMeta, String> {
    check_optional_control(control)?;
    let hash = canonical_info_hash(&magnet.info_hash);
    if hash.is_some() || magnet.info_hash.is_empty() {
        if let Some(meta) = fetch_exact_source_metadata(
            magnet,
            exact_sources,
            hash.as_deref(),
            headers,
            proxy,
            control,
        )? {
            return Ok(meta);
        }
    }
    let _hash = hash.ok_or_else(|| {
        if magnet.info_hash.is_empty() && !exact_sources.is_empty() {
            "无法从磁力链接的 xs 地址读取有效种子元数据".into()
        } else {
            format!("magnet info_hash 无效: {}", magnet.info_hash)
        }
    })?;
    match fetch_metadata_from_swarm(magnet, headers, proxy, enable_dht, control) {
        Ok(meta) => Ok(meta),
        Err(error) if is_fatal_bt_error(&error) => Err(error),
        Err(swarm_error) => Err(format!("未能取得种子元数据：{swarm_error}")),
    }
}

fn canonical_info_hash(value: &str) -> Option<String> {
    let value = value.trim().trim_start_matches("urn:btih:");
    let upper = value.to_ascii_uppercase();
    if upper.len() == 40 && upper.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(upper);
    }
    if upper.len() == 32 {
        let bytes = decode_base32(&upper)?;
        if bytes.len() == 20 {
            return Some(bytes.iter().map(|byte| format!("{byte:02X}")).collect());
        }
    }
    None
}

fn decode_base32(value: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits: u32 = 0;
    let mut bit_count = 0;
    let mut out = Vec::new();
    for byte in value.bytes() {
        let index = ALPHABET.iter().position(|&item| item == byte)?;
        bits = (bits << 5) | index as u32;
        bit_count += 5;
        if bit_count >= 8 {
            bit_count -= 8;
            out.push((bits >> bit_count) as u8);
            bits &= (1 << bit_count) - 1;
        }
    }
    Some(out)
}

fn info_hash_from_torrent(bytes: &[u8]) -> Option<String> {
    let mut rest = bytes.strip_prefix(b"d")?;
    while rest.first() != Some(&b'e') {
        let (key, value_start) = bencode::parse_value(rest).ok()?;
        let (_, next) = bencode::parse_value(value_start).ok()?;
        if key.as_bytes()? == b"info" {
            let consumed = value_start.len().checked_sub(next.len())?;
            return Some(crate::crypto_lite::sha1_hex(&value_start[..consumed]));
        }
        rest = next;
    }
    None
}

fn download_swarm(
    meta: &TorrentMeta,
    output: &Path,
    control: &Path,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    options: TorrentOptions,
    reporter: &mut dyn FnMut(TorrentTelemetry),
) -> Result<u64, String> {
    let mut peers = resolve_hint_peers(&meta.hint_peers);
    let mut discovered = false;
    let mut telemetry = TorrentTelemetry {
        peer_count: peers.len().min(u32::MAX as usize) as u32,
        ..TorrentTelemetry::default()
    };
    reporter(telemetry);
    let mut seen = BTreeSet::new();
    let mut last = "all peers failed".to_string();
    let mut index = 0;
    while index < options.max_connections.clamp(10, 1000) {
        if index == peers.len() {
            if discovered {
                break;
            }
            check_torrent_control(control)?;
            discovered = true;
            for peer in announce_peers(meta, headers, proxy, options.enable_dht, Some(control))? {
                if !peers.contains(&peer) {
                    peers.push(peer);
                }
            }
            if index == peers.len() {
                if seen.is_empty()
                    && matches!(
                        crate::http_engine::proxy_route(proxy),
                        Ok(crate::http_engine::ProxyRoute::Manual(_))
                    )
                {
                    last = "当前代理模式不支持 UDP Tracker/DHT，且未发现可用 HTTP Tracker 或对端"
                        .into();
                }
                break;
            }
        }
        let peer = peers[index];
        index += 1;
        if !seen.insert(peer) {
            continue;
        }
        let mut extra = Vec::new();
        match download_from_peer_ex_with_proxy(
            peer,
            meta,
            output,
            control,
            proxy,
            &mut extra,
            &mut telemetry,
            reporter,
            &options.selection_path,
        ) {
            Ok(len) => return Ok(len),
            Err(error) if is_fatal_bt_error(&error) => return Err(error),
            Err(error) => last = error,
        }
        for addr in extra {
            if !peers.contains(&addr) {
                peers.push(addr);
            }
        }
        check_torrent_control(control)?;
    }
    Err(last)
}

fn announce_peers(
    meta: &TorrentMeta,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    enable_dht: bool,
    control: Option<&Path>,
) -> Result<Vec<std::net::SocketAddr>, String> {
    check_optional_control(control)?;
    check_bt_proxy_allowed(proxy)?;
    let info_hash = decode_info_hash(&meta.info_hash)?;
    let mut peers = resolve_hint_peers(&meta.hint_peers);
    let announces: Vec<String> = if meta.announce.is_empty() {
        DEFAULT_TRACKERS
            .iter()
            .map(|url| (*url).to_string())
            .collect()
    } else {
        meta.announce.clone()
    };
    for announce in announces.iter().take(64) {
        check_optional_control(control)?;
        if peers.len() >= 1000 {
            break;
        }
        if announce.starts_with("udp://") {
            let Some((host, port)) = parse_udp_tracker(announce) else {
                continue;
            };
            if !udp_allowed_under_proxy(proxy, &format!("{host}:{port}"), control)? {
                continue;
            }
            match announce_udp(announce, &info_hash, meta.length, control) {
                Ok(found) => peers.extend(found.into_iter().take(1000 - peers.len())),
                Err(error) if is_fatal_bt_error(&error) => return Err(error),
                Err(_) => {}
            }
            continue;
        }
        if !announce.starts_with("http://") && !announce.starts_with("https://") {
            continue;
        }
        let sep = if announce.contains('?') { "&" } else { "?" };
        let url = format!(
            "{announce}{sep}info_hash={}&peer_id={}&port=6881&uploaded=0&downloaded=0&left={}&compact=1",
            percent_encode(&info_hash),
            percent_encode(b"-HL0001-0123456789ab"),
            meta.length
        );
        let tracker_headers = strip_sensitive_headers(headers);
        match fetch_torrent_http_bytes(&url, &tracker_headers, proxy, 1024 * 1024, control, true) {
            Ok((200, body)) => {
                peers.extend(
                    parse_compact_peers(&body)
                        .into_iter()
                        .take(1000 - peers.len()),
                );
            }
            Err(error) if is_fatal_bt_error(&error) => return Err(error),
            _ => {}
        }
    }
    if enable_dht && peers.len() < 1000 {
        check_optional_control(control)?;
        match dht_get_peers(&info_hash, proxy, control) {
            Ok(found) => peers.extend(found.into_iter().take(1000 - peers.len())),
            Err(error) if is_fatal_bt_error(&error) => return Err(error),
            Err(_) => {}
        }
    }
    peers.sort_unstable();
    peers.dedup();
    Ok(peers)
}

/// 不可信来源（peer / 种子）声明的单个 ut_metadata 块或 torrent piece 的最大尺寸。
/// 在分配前拒绝超额声明，避免恶意输入让常驻 Core 进程 OOM / abort。
const MAX_UT_METADATA_BYTES: usize = 16 * 1024 * 1024;
/// torrent piece length 的上限；正常种子远小于此值，超过即视为恶意或损坏。
const MAX_PIECE_LENGTH: u64 = 256 * 1024 * 1024;

const DEFAULT_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "http://tracker.openbittorrent.com:80/announce",
];

fn resolve_hint_peers(hints: &[String]) -> Vec<std::net::SocketAddr> {
    let mut peers = Vec::new();
    for hint in hints.iter().take(1000) {
        if let Ok(addr) = hint.parse::<std::net::SocketAddr>() {
            peers.push(addr);
        }
    }
    peers
}

fn fetch_metadata_from_swarm(
    magnet: &TorrentMeta,
    headers: &std::collections::HashMap<String, String>,
    proxy: &str,
    enable_dht: bool,
    control: Option<&Path>,
) -> Result<TorrentMeta, String> {
    check_optional_control(control)?;
    check_bt_proxy_allowed(proxy)?;
    let mut last = "没有节点提供种子元数据".to_string();
    let mut queue = resolve_hint_peers(&magnet.hint_peers);
    let mut discovered = false;
    let mut seen = BTreeSet::new();
    let mut index = 0;
    while index < 24 {
        check_optional_control(control)?;
        if index == queue.len() {
            if discovered {
                break;
            }
            discovered = true;
            for peer in announce_peers(magnet, headers, proxy, enable_dht, control)? {
                if !queue.contains(&peer) {
                    queue.push(peer);
                }
            }
            if index == queue.len() {
                if seen.is_empty()
                    && matches!(
                        crate::http_engine::proxy_route(proxy),
                        Ok(crate::http_engine::ProxyRoute::Manual(_))
                    )
                {
                    last = "当前代理模式不支持 UDP Tracker/DHT，且未发现可用 HTTP Tracker 或对端"
                        .into();
                }
                break;
            }
        }
        let peer = queue[index];
        index += 1;
        if !seen.insert(peer) {
            continue;
        }
        let mut extra = Vec::new();
        match fetch_ut_metadata_from_peer_with_proxy(peer, magnet, proxy, &mut extra, control) {
            Ok(meta) => return Ok(meta),
            Err(error) if is_fatal_bt_error(&error) => return Err(error),
            Err(error) => last = error,
        }
        for addr in extra {
            if !queue.contains(&addr) {
                queue.push(addr);
            }
        }
    }
    Err(last)
}

pub fn parse_udp_tracker(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("udp://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some((host, port)) = authority.rsplit_once(':') {
        Some((host.to_string(), port.parse().ok()?))
    } else {
        Some((authority.to_string(), 80))
    }
}

pub fn udp_connect_request(transaction_id: u32) -> [u8; 16] {
    let mut packet = [0u8; 16];
    packet[..8].copy_from_slice(&0x0417_2710_1980_u64.to_be_bytes());
    packet[8..12].copy_from_slice(&0u32.to_be_bytes());
    packet[12..16].copy_from_slice(&transaction_id.to_be_bytes());
    packet
}

fn udp_recv_controlled(
    socket: &std::net::UdpSocket,
    buf: &mut [u8],
    timeout: Duration,
    control: Option<&Path>,
) -> Result<usize, String> {
    let deadline = Instant::now() + timeout;
    loop {
        check_optional_control(control)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("udp tracker response timed out".into());
        }
        let slice = if control.is_some_and(|path| !path.as_os_str().is_empty()) {
            remaining.min(CONTROL_POLL_SLICE)
        } else {
            remaining
        };
        socket
            .set_read_timeout(Some(slice))
            .map_err(|error| error.to_string())?;
        match socket.recv(buf) {
            Ok(count) => return Ok(count),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn announce_udp(
    url: &str,
    info_hash: &[u8],
    left: u64,
    control: Option<&Path>,
) -> Result<Vec<std::net::SocketAddr>, String> {
    use std::net::UdpSocket;
    check_optional_control(control)?;
    let (host, port) = parse_udp_tracker(url).ok_or_else(|| "udp tracker URL 无效".to_string())?;
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|error| error.to_string())?;
    let target = format!("{host}:{port}");
    socket.connect(target).map_err(|error| error.to_string())?;
    let tx = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        & 0xffff_ffff) as u32;
    socket
        .send(&udp_connect_request(tx))
        .map_err(|error| error.to_string())?;
    let mut buf = [0u8; 1024];
    let count = udp_recv_controlled(&socket, &mut buf, Duration::from_secs(4), control)?;
    if count < 16 || be32(&buf[0..4]) != 0 {
        return Err("udp tracker connect 失败".into());
    }
    if be32(&buf[4..8]) != tx {
        return Err("udp tracker transaction mismatch".into());
    }
    let connection_id = &buf[8..16];
    let tx2 = tx.wrapping_add(1);
    let mut announce = Vec::with_capacity(98);
    announce.extend_from_slice(connection_id);
    announce.extend_from_slice(&1u32.to_be_bytes());
    announce.extend_from_slice(&tx2.to_be_bytes());
    announce.extend_from_slice(info_hash);
    announce.extend_from_slice(b"-HL0001-0123456789ab");
    announce.extend_from_slice(&0u64.to_be_bytes());
    announce.extend_from_slice(&left.to_be_bytes());
    announce.extend_from_slice(&0u64.to_be_bytes());
    announce.extend_from_slice(&0u32.to_be_bytes());
    announce.extend_from_slice(&0u32.to_be_bytes());
    announce.extend_from_slice(&tx2.to_be_bytes());
    announce.extend_from_slice(&((-1i32) as u32).to_be_bytes());
    announce.extend_from_slice(&6881u16.to_be_bytes());
    socket.send(&announce).map_err(|error| error.to_string())?;
    let count = udp_recv_controlled(&socket, &mut buf, Duration::from_secs(4), control)?;
    if count < 20 || be32(&buf[0..4]) != 1 || be32(&buf[4..8]) != tx2 {
        return Err("udp tracker announce 失败".into());
    }
    Ok(decode_compact(&buf[20..count]))
}

pub fn krpc_get_peers_query(txid: &[u8], node_id: &[u8], info_hash: &[u8]) -> Vec<u8> {
    let mut out = b"d1:ad2:id20:".to_vec();
    out.extend_from_slice(node_id);
    out.extend_from_slice(b"9:info_hash20:");
    out.extend_from_slice(info_hash);
    out.extend_from_slice(b"e1:q9:get_peers1:t");
    out.extend_from_slice(format!("{}:", txid.len()).as_bytes());
    out.extend_from_slice(txid);
    out.extend_from_slice(b"1:y1:qe");
    out
}

#[cfg(test)]
pub fn parse_krpc_peers(body: &[u8]) -> (Vec<std::net::SocketAddr>, Vec<std::net::SocketAddr>) {
    let Ok(value) = bencode::parse(body) else {
        return (Vec::new(), Vec::new());
    };
    let Some(dict) = value.as_dict() else {
        return (Vec::new(), Vec::new());
    };
    krpc_reply_peers(dict)
}

fn krpc_reply_peers(
    dict: &std::collections::BTreeMap<Vec<u8>, BValue>,
) -> (Vec<std::net::SocketAddr>, Vec<std::net::SocketAddr>) {
    let Some(reply) = dict.get(b"r".as_ref()).and_then(BValue::as_dict) else {
        return (Vec::new(), Vec::new());
    };
    let mut peers = Vec::new();
    if let Some(values) = reply.get(b"values".as_ref()) {
        match values {
            BValue::List(items) => {
                for item in items {
                    if let Some(bytes) = item.as_bytes() {
                        peers.extend(decode_compact(bytes));
                    }
                }
            }
            BValue::Bytes(bytes) => peers.extend(decode_compact(bytes)),
            _ => {}
        }
    }
    let nodes = reply
        .get(b"nodes".as_ref())
        .and_then(BValue::as_bytes)
        .map(decode_compact_nodes)
        .unwrap_or_default();
    (peers, nodes)
}

pub fn decode_compact_nodes(raw: &[u8]) -> Vec<std::net::SocketAddr> {
    raw.as_chunks::<26>()
        .0
        .iter()
        .map(|chunk| {
            let ip = std::net::Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]);
            let port = u16::from_be_bytes([chunk[24], chunk[25]]);
            std::net::SocketAddr::from((ip, port))
        })
        .collect()
}

const DHT_BOOTSTRAP_HOSTS: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
    "dht.libtorrent.org:25401",
];

fn dht_get_peers(
    info_hash: &[u8],
    proxy: &str,
    control: Option<&Path>,
) -> Result<Vec<std::net::SocketAddr>, String> {
    check_optional_control(control)?;
    check_bt_proxy_allowed(proxy)?;
    match crate::http_engine::proxy_route(proxy).map_err(|e| e.to_string())? {
        crate::http_engine::ProxyRoute::Manual(_) => Ok(Vec::new()),
        crate::http_engine::ProxyRoute::Direct => {
            dht_get_peers_with_gate(info_hash, DHT_BOOTSTRAP_HOSTS, control, |_, _| Ok(true))
        }
        crate::http_engine::ProxyRoute::System => {
            let mut cache = std::collections::HashMap::<String, bool>::new();
            dht_get_peers_with_gate(info_hash, DHT_BOOTSTRAP_HOSTS, control, |target, ctrl| {
                if let Some(&allowed) = cache.get(target) {
                    check_optional_control(ctrl)?;
                    return Ok(allowed);
                }
                let allowed = udp_allowed_under_proxy(proxy, target, ctrl)?;
                cache.insert(target.to_string(), allowed);
                Ok(allowed)
            })
        }
    }
}

fn dht_get_peers_with_gate(
    info_hash: &[u8],
    bootstrap_hosts: &[&str],
    control: Option<&Path>,
    mut udp_allowed: impl FnMut(&str, Option<&Path>) -> Result<bool, String>,
) -> Result<Vec<std::net::SocketAddr>, String> {
    use std::net::{ToSocketAddrs, UdpSocket};
    check_optional_control(control)?;
    let mut bootstrap = Vec::new();
    for &host in bootstrap_hosts {
        check_optional_control(control)?;
        if !udp_allowed(host, control)? {
            continue;
        }
        if let Ok(addrs) = host.to_socket_addrs() {
            for addr in addrs.filter(std::net::SocketAddr::is_ipv4).take(1) {
                let addr_str = addr.to_string();
                if addr_str != host && !udp_allowed(&addr_str, control)? {
                    continue;
                }
                bootstrap.push(addr);
            }
        }
    }
    if bootstrap.is_empty() {
        return Ok(Vec::new());
    }
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|error| error.to_string())?;
    socket
        .set_read_timeout(Some(CONTROL_POLL_SLICE))
        .map_err(|error| error.to_string())?;
    let node_id = crate::crypto_lite::sha1(format!("hls-v6-{}", std::process::id()).as_bytes());
    let mut pending = std::collections::BTreeMap::new();
    let mut queried = 0u16;
    for target in bootstrap.iter().copied() {
        check_optional_control(control)?;
        let tx = queried.to_be_bytes();
        pending.insert(tx, target);
        let _ = socket.send_to(&krpc_get_peers_query(&tx, &node_id, info_hash), target);
        queried = queried.saturating_add(1);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut peers = Vec::new();
    while Instant::now() < deadline {
        check_optional_control(control)?;
        let mut buf = [0u8; 2048];
        match socket.recv_from(&mut buf) {
            Ok((count, source)) => {
                let Ok(BValue::Dict(dict)) = bencode::parse(&buf[..count]) else {
                    continue;
                };
                let Some(tx) = dict
                    .get(b"t".as_ref())
                    .and_then(BValue::as_bytes)
                    .and_then(|raw| <[u8; 2]>::try_from(raw).ok())
                else {
                    continue;
                };
                if pending.get(&tx) != Some(&source)
                    || dict.get(b"y".as_ref()).and_then(BValue::as_str) != Some("r")
                {
                    continue;
                }
                pending.remove(&tx);
                let (found, closer) = krpc_reply_peers(&dict);
                peers.extend(found);
                for node in closer.into_iter().take(8) {
                    if queried >= 24 {
                        break;
                    }
                    check_optional_control(control)?;
                    if !udp_allowed(&node.to_string(), control)? {
                        continue;
                    }
                    let tx = queried.to_be_bytes();
                    pending.insert(tx, node);
                    let _ = socket.send_to(&krpc_get_peers_query(&tx, &node_id, info_hash), node);
                    queried = queried.saturating_add(1);
                }
            }
            Err(_) => continue,
        }
    }
    peers.sort_unstable();
    peers.dedup();
    Ok(peers)
}

#[cfg(test)]
#[allow(dead_code)]
fn fetch_ut_metadata_from_peer(
    addr: std::net::SocketAddr,
    magnet: &TorrentMeta,
    extra_peers: &mut Vec<std::net::SocketAddr>,
    control: Option<&Path>,
) -> Result<TorrentMeta, String> {
    fetch_ut_metadata_from_peer_with_proxy(addr, magnet, "", extra_peers, control)
}

fn fetch_ut_metadata_from_peer_with_proxy(
    addr: std::net::SocketAddr,
    magnet: &TorrentMeta,
    proxy: &str,
    extra_peers: &mut Vec<std::net::SocketAddr>,
    control: Option<&Path>,
) -> Result<TorrentMeta, String> {
    use std::io::Write;
    check_optional_control(control)?;
    let mut stream = connect_bt_peer_tcp(addr, proxy, control)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(12)))
        .map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(12)))
        .map_err(|error| error.to_string())?;
    let info_hash = decode_info_hash(&magnet.info_hash)?;
    let mut handshake = Vec::from([19u8]);
    handshake.extend_from_slice(b"BitTorrent protocol");
    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10;
    handshake.extend_from_slice(&reserved);
    handshake.extend_from_slice(&info_hash);
    handshake.extend_from_slice(b"-HL0001-0123456789ab");
    stream
        .write_all(&handshake)
        .map_err(|error| error.to_string())?;
    let mut peer_hs = [0u8; 68];
    read_exact_controlled(
        &mut stream,
        &mut peer_hs,
        Instant::now() + Duration::from_secs(12),
        control,
    )?;
    if &peer_hs[28..48] != info_hash.as_slice() {
        return Err("peer info_hash mismatch".into());
    }
    if peer_hs[25] & 0x10 == 0 {
        return Err("peer 不支持扩展协议".into());
    }
    let handshake_body = b"d1:md11:ut_metadatai1e6:ut_pexi2ee1:pi6881ee";
    send_extended(&mut stream, 0, handshake_body)?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut metadata_id = 0u8;
    let mut metadata_size = 0usize;
    for _ in 0..24 {
        let (id, body) = read_message(&mut stream, deadline, control)?;
        take_extended(id, &body, extra_peers);
        if id != 20 || body.is_empty() {
            continue;
        }
        if body[0] == 0 {
            let (value, _) = bencode::parse_value(&body[1..])?;
            let dict = value
                .as_dict()
                .ok_or_else(|| "extended handshake 不是 dict".to_string())?;
            if let Some(size) = dict.get(b"metadata_size".as_ref()).and_then(BValue::as_int) {
                if size > MAX_UT_METADATA_BYTES as i64 {
                    return Err(format!(
                        "peer metadata_size {size} 超过上限 {MAX_UT_METADATA_BYTES}"
                    ));
                }
                metadata_size = usize::try_from(size.max(0))
                    .map_err(|_| format!("peer metadata_size {size} 无法表示"))?;
            }
            if let Some(m) = dict.get(b"m".as_ref()).and_then(BValue::as_dict) {
                if let Some(id) = m.get(b"ut_metadata".as_ref()).and_then(BValue::as_int) {
                    metadata_id = u8::try_from(id).unwrap_or(0);
                }
            }
            break;
        }
    }
    if metadata_id == 0 {
        return Err("peer 没有 ut_metadata".into());
    }
    if metadata_size == 0 {
        return Err("peer 没有 metadata_size".into());
    }
    let pieces = metadata_size.div_ceil(16 * 1024);
    let mut info = vec![0u8; metadata_size];
    for index in 0..pieces {
        check_optional_control(control)?;
        let request = format!("d8:msg_typei0e5:piecei{index}ee");
        send_extended(&mut stream, metadata_id, request.as_bytes())?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let (id, body) = read_message(&mut stream, deadline, control)?;
            take_extended(id, &body, extra_peers);
            if id != 20 || body.len() < 2 || body[0] != 1 {
                continue;
            }
            let (header, rest) = bencode::parse_value(&body[1..])?;
            let dict = header
                .as_dict()
                .ok_or_else(|| "ut_metadata 不是 dict".to_string())?;
            let msg_type = dict
                .get(b"msg_type".as_ref())
                .and_then(BValue::as_int)
                .unwrap_or(-1);
            if msg_type == 2 {
                return Err("peer 拒绝提供元数据".into());
            }
            if msg_type != 1 {
                continue;
            }
            let piece = dict
                .get(b"piece".as_ref())
                .and_then(BValue::as_int)
                .unwrap_or(-1);
            if piece != index as i64 {
                continue;
            }
            let start = index * 16 * 1024;
            let end = (start + 16 * 1024).min(info.len());
            if rest.len() != end - start {
                return Err("ut_metadata piece length mismatch".into());
            }
            info[start..end].copy_from_slice(rest);
            break;
        }
    }
    if crate::crypto_lite::sha1_hex(&info).to_ascii_uppercase()
        != canonical_info_hash(&magnet.info_hash).unwrap_or_default()
    {
        return Err("ut_metadata info_hash 不匹配".into());
    }
    let mut torrent = b"d4:info".to_vec();
    torrent.extend_from_slice(&info);
    torrent.push(b'e');
    let mut parsed = parse_torrent_file(&torrent)?;
    if parsed.name == "torrent" && magnet.name != "torrent" {
        parsed.name = magnet.name.clone();
    }
    parsed.web_seeds.extend(magnet.web_seeds.iter().cloned());
    parsed.announce.extend(magnet.announce.iter().cloned());
    parsed.hint_peers.extend(magnet.hint_peers.iter().cloned());
    parsed.announce.sort();
    parsed.announce.dedup();
    parsed.web_seeds.sort();
    parsed.web_seeds.dedup();
    parsed.hint_peers.sort();
    parsed.hint_peers.dedup();
    Ok(parsed)
}

fn send_extended(
    stream: &mut std::net::TcpStream,
    ext_id: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut body = Vec::with_capacity(payload.len() + 1);
    body.push(ext_id);
    body.extend_from_slice(payload);
    send_message(stream, 20, &body)
}

fn take_extended(id: u8, body: &[u8], extra_peers: &mut Vec<std::net::SocketAddr>) {
    // Incoming IDs are the ones we advertised in our extended handshake.
    const MAX_EXTRA_PEERS: usize = 1000;
    if id == 20 && body.first() == Some(&2) && extra_peers.len() < MAX_EXTRA_PEERS {
        let remaining = MAX_EXTRA_PEERS - extra_peers.len();
        extra_peers.extend(parse_ut_pex(&body[1..]).into_iter().take(remaining));
    }
}

pub fn parse_ut_pex(payload: &[u8]) -> Vec<std::net::SocketAddr> {
    let Ok(value) = bencode::parse(payload) else {
        return Vec::new();
    };
    let Some(dict) = value.as_dict() else {
        return Vec::new();
    };
    dict.get(b"added".as_ref())
        .and_then(BValue::as_bytes)
        .map(decode_compact)
        .unwrap_or_default()
}

pub fn parse_compact_peers(body: &[u8]) -> Vec<std::net::SocketAddr> {
    let Ok(BValue::Dict(dict)) = bencode::parse(body) else {
        return Vec::new();
    };
    if dict.contains_key(b"failure reason".as_ref()) {
        return Vec::new();
    }
    dict.get(b"peers".as_ref())
        .and_then(BValue::as_bytes)
        .map(decode_compact)
        .unwrap_or_default()
}

fn decode_compact(raw: &[u8]) -> Vec<std::net::SocketAddr> {
    if !raw.len().is_multiple_of(6) {
        return Vec::new();
    }
    raw.as_chunks::<6>()
        .0
        .iter()
        .map(|chunk| {
            let ip = std::net::Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            std::net::SocketAddr::from((ip, port))
        })
        .collect()
}

// 解析大端 u32。所有调用点都必须位于对应消息的长度守卫之内；长度不足说明
// 解析逻辑与守卫脱节，宁可显式 panic 也不能静默用错数据。
fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("be32 slice shorter than 4 bytes"))
}

fn decode_info_hash(value: &str) -> Result<Vec<u8>, String> {
    if let Some(canonical) = canonical_info_hash(value) {
        let mut out = Vec::with_capacity(20);
        for index in (0..40).step_by(2) {
            out.push(
                u8::from_str_radix(&canonical[index..index + 2], 16)
                    .map_err(|error| error.to_string())?,
            );
        }
        return Ok(out);
    }
    Err("info_hash must be 40 hex chars".into())
}

fn percent_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("%{byte:02X}")).collect()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn download_from_peer_ex_with_telemetry(
    addr: std::net::SocketAddr,
    meta: &TorrentMeta,
    output: &Path,
    control: &Path,
    extra_peers: &mut Vec<std::net::SocketAddr>,
    telemetry: &mut TorrentTelemetry,
    reporter: &mut dyn FnMut(TorrentTelemetry),
    selection_path: &Path,
) -> Result<u64, String> {
    download_from_peer_ex_with_proxy(
        addr,
        meta,
        output,
        control,
        "",
        extra_peers,
        telemetry,
        reporter,
        selection_path,
    )
}

fn compute_selected_progress(
    meta: &TorrentMeta,
    file: &mut fs::File,
    selection_cache: &PieceSelectionCache<'_>,
) -> (Vec<usize>, u64, u64) {
    let mut pending = Vec::new();
    let mut downloaded = 0u64;
    let mut selected_total = 0u64;
    for (index, hash) in meta.pieces.iter().enumerate() {
        if !selection_cache.selected_now(index) {
            continue;
        }
        let start = index as u64 * meta.piece_length;
        let piece_bytes = (meta.length - start).min(meta.piece_length);
        selected_total = selected_total.saturating_add(piece_bytes);
        if piece_is_complete(file, start, piece_bytes as usize, hash) {
            downloaded = downloaded.saturating_add(piece_bytes);
        } else {
            pending.push(index);
        }
    }
    (pending, downloaded, selected_total)
}

#[derive(Clone, Copy)]
struct PeerTimeouts {
    unchoke: Duration,
    block: Duration,
    reader_idle: Duration,
}

impl Default for PeerTimeouts {
    fn default() -> Self {
        Self {
            unchoke: Duration::from_secs(30),
            block: Duration::from_secs(30),
            reader_idle: Duration::from_secs(35),
        }
    }
}

fn mark_file_sparse(_file: &fs::File) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        const FSCTL_SET_SPARSE: u32 = 0x000900C4;
        let mut returned = 0u32;
        // SAFETY: `_file` owns a valid open Win32 file handle for the duration of this
        // synchronous `DeviceIoControl` call (`lpOverlapped` is null), `FSCTL_SET_SPARSE`
        // takes no input or output buffers, and `returned` is a writable `u32` stack slot.
        unsafe {
            let _ = DeviceIoControl(
                _file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                0,
                &mut returned,
                core::ptr::null_mut(),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn download_from_peer_ex_with_proxy(
    addr: std::net::SocketAddr,
    meta: &TorrentMeta,
    output: &Path,
    control: &Path,
    proxy: &str,
    extra_peers: &mut Vec<std::net::SocketAddr>,
    telemetry: &mut TorrentTelemetry,
    reporter: &mut dyn FnMut(TorrentTelemetry),
    selection_path: &Path,
) -> Result<u64, String> {
    download_from_peer_with_timeouts(
        addr,
        meta,
        output,
        control,
        proxy,
        extra_peers,
        telemetry,
        reporter,
        selection_path,
        PeerTimeouts::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn download_from_peer_with_timeouts(
    addr: std::net::SocketAddr,
    meta: &TorrentMeta,
    output: &Path,
    control: &Path,
    proxy: &str,
    extra_peers: &mut Vec<std::net::SocketAddr>,
    telemetry: &mut TorrentTelemetry,
    reporter: &mut dyn FnMut(TorrentTelemetry),
    selection_path: &Path,
    timeouts: PeerTimeouts,
) -> Result<u64, String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(output)
        .map_err(|error| error.to_string())?;
    mark_file_sparse(&file);
    file.set_len(meta.length)
        .map_err(|error| error.to_string())?;
    let mut selection_cache = PieceSelectionCache::new(meta, selection_path)?;
    let (initial_pending, mut downloaded, mut selected_total) =
        compute_selected_progress(meta, &mut file, &selection_cache);
    let progress = progress_path(output);
    crate::http_engine::write_progress(&progress, downloaded, selected_total, 0.0, "downloading");
    if initial_pending.is_empty() {
        return Ok(selected_total);
    }
    let mut stream = connect_bt_peer_tcp(addr, proxy, Some(control))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|error| error.to_string())?;
    let info_hash = decode_info_hash(&meta.info_hash)?;
    let mut handshake = Vec::from([19u8]);
    handshake.extend_from_slice(b"BitTorrent protocol");
    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10;
    handshake.extend_from_slice(&reserved);
    handshake.extend_from_slice(&info_hash);
    handshake.extend_from_slice(b"-HL0001-0123456789ab");
    stream
        .write_all(&handshake)
        .map_err(|error| error.to_string())?;
    let mut peer_hs = [0u8; 68];
    stream
        .read_exact(&mut peer_hs)
        .map_err(|error| format!("peer handshake read from {addr}: {error}"))?;
    if &peer_hs[28..48] != info_hash.as_slice() {
        return Err("peer info_hash mismatch".into());
    }
    telemetry.peer_count = telemetry.peer_count.max(1);
    reporter(*telemetry);
    if peer_hs[25] & 0x10 != 0 {
        send_extended(
            &mut stream,
            0,
            b"d1:md11:ut_metadatai1e6:ut_pexi2ee1:pi6881ee",
        )?;
    }
    send_message(&mut stream, 2, &[])?; // interested
    let reader = PeerMessageReader::start_with_idle_timeout(&stream, addr, timeouts.reader_idle)?;
    let mut unchoked = false;
    let mut peer_pieces = vec![false; meta.pieces.len()];
    // A complete bitfield lets us avoid requests the peer must ignore. HAVE
    // messages only add availability and therefore do not establish absence.
    let mut peer_availability_known = false;
    loop {
        selection_cache.maybe_refresh(meta)?;
        let (pending, refreshed_downloaded, refreshed_total) =
            compute_selected_progress(meta, &mut file, &selection_cache);
        downloaded = refreshed_downloaded;
        selected_total = refreshed_total;
        crate::http_engine::write_progress(
            &progress,
            downloaded,
            selected_total,
            0.0,
            "downloading",
        );
        if pending.is_empty() {
            break;
        }
        let pending = if peer_availability_known {
            pending
                .into_iter()
                .filter(|index| peer_pieces[*index])
                .collect::<Vec<_>>()
        } else {
            pending
        };
        if pending.is_empty() {
            return Err("peer has no available pending pieces".into());
        }
        'pieces: for index in pending {
            reader.reset_deadline();
            let mut progress_deadline = Instant::now()
                + if unchoked {
                    timeouts.block
                } else {
                    timeouts.unchoke
                };
            if !unchoked {
                while !unchoked {
                    check_torrent_control(control)?;
                    if !selection_cache.is_selected(meta, index)? {
                        continue 'pieces;
                    }
                    if Instant::now() >= progress_deadline {
                        return Err("peer unchoke timed out".into());
                    }
                    let Some(message) =
                        reader.recv_timeout(Duration::from_millis(100).min(timeouts.unchoke))?
                    else {
                        continue;
                    };
                    match message {
                        (1, _) => {
                            unchoked = true;
                            progress_deadline = Instant::now() + timeouts.block;
                            reader.reset_deadline();
                        }
                        (0, _) => unchoked = false,
                        (id, body) => {
                            peer_availability_known |=
                                note_peer_availability(id, &body, &mut peer_pieces);
                            take_extended(id, &body, extra_peers);
                        }
                    }
                }
            }
            check_torrent_control(control)?;
            if peer_availability_known && !peer_pieces[index] {
                continue 'pieces;
            }
            let hash = &meta.pieces[index];
            let start = index as u64 * meta.piece_length;
            let len = ((meta.length - start).min(meta.piece_length)) as usize;
            let mut piece = vec![0u8; len];
            let mut filled = 0;
            while filled < len {
                while !unchoked {
                    check_torrent_control(control)?;
                    if !selection_cache.is_selected(meta, index)? {
                        continue 'pieces;
                    }
                    if Instant::now() >= progress_deadline {
                        return Err("peer unchoke timed out".into());
                    }
                    let Some((id, body)) =
                        reader.recv_timeout(Duration::from_millis(100).min(timeouts.unchoke))?
                    else {
                        continue;
                    };
                    match id {
                        1 => {
                            unchoked = true;
                            progress_deadline = Instant::now() + timeouts.block;
                            reader.reset_deadline();
                        }
                        0 => unchoked = false,
                        _ => {
                            peer_availability_known |=
                                note_peer_availability(id, &body, &mut peer_pieces);
                            take_extended(id, &body, extra_peers);
                        }
                    }
                }
                if !selection_cache.is_selected(meta, index)? {
                    continue 'pieces;
                }
                let block = (len - filled).min(16 * 1024);
                let mut payload = Vec::new();
                payload.extend_from_slice(&(index as u32).to_be_bytes());
                payload.extend_from_slice(&(filled as u32).to_be_bytes());
                payload.extend_from_slice(&(block as u32).to_be_bytes());
                reader.reset_deadline();
                send_message(&mut stream, 6, &payload)?;
                loop {
                    if let Err(error) = check_torrent_control(control) {
                        let _ = send_message(&mut stream, 8, &payload);
                        return Err(error);
                    }
                    if !selection_cache.is_selected(meta, index)? {
                        let _ = send_message(&mut stream, 8, &payload);
                        continue 'pieces;
                    }
                    if Instant::now() >= progress_deadline {
                        return Err("peer block timed out".into());
                    }
                    let Some((id, body)) =
                        reader.recv_timeout(Duration::from_millis(100).min(timeouts.block))?
                    else {
                        continue;
                    };
                    if id == 1 {
                        unchoked = true;
                    } else if id == 0 {
                        unchoked = false;
                        progress_deadline = Instant::now() + timeouts.unchoke;
                        reader.reset_deadline();
                        let _ = send_message(&mut stream, 8, &payload);
                        break;
                    } else if id == 7 {
                        if body.len() < 8 {
                            return Err("truncated peer piece message".into());
                        }
                        let piece_index = be32(&body[..4]) as usize;
                        let begin = be32(&body[4..8]) as usize;
                        let data = &body[8..];
                        if piece_index != index || begin != filled {
                            continue; // late response for a canceled or superseded request
                        }
                        if data.len() != block || begin + data.len() > piece.len() {
                            return Err(format!(
                                "invalid peer piece block: index={piece_index} begin={begin} length={}",
                                data.len()
                            ));
                        }
                        piece[begin..begin + data.len()].copy_from_slice(data);
                        filled += data.len();
                        progress_deadline = Instant::now() + timeouts.block;
                        reader.reset_deadline();
                        break;
                    } else {
                        peer_availability_known |=
                            note_peer_availability(id, &body, &mut peer_pieces);
                        take_extended(id, &body, extra_peers);
                    }
                }
            }
            if crate::crypto_lite::sha1(&piece) != *hash {
                return Err(format!("piece {index} hash mismatch"));
            }
            {
                let _suspend = reader.suspend_deadline_guard();
                crate::net_policy::consume(piece.len(), || check_torrent_control(control))?;
                file.seek(SeekFrom::Start(start))
                    .map_err(|error| error.to_string())?;
                file.write_all(&piece).map_err(|error| error.to_string())?;
            }
            downloaded = downloaded
                .saturating_add(piece.len() as u64)
                .min(selected_total);
            crate::http_engine::write_progress(
                &progress,
                downloaded,
                selected_total,
                0.0,
                "downloading",
            );
        }
    }
    telemetry.seed_count =
        u32::from(!peer_pieces.is_empty() && peer_pieces.iter().all(|available| *available));
    reporter(*telemetry);
    Ok(selected_total)
}

struct PieceSelectionCache<'a> {
    path: &'a Path,
    selected: Vec<bool>,
    raw_bytes: Option<Vec<u8>>,
    last_checked: Instant,
}

impl<'a> PieceSelectionCache<'a> {
    const REFRESH_INTERVAL: Duration = Duration::from_millis(50);

    fn new(meta: &TorrentMeta, path: &'a Path) -> Result<Self, String> {
        let mut cache = Self {
            path,
            selected: vec![true; meta.pieces.len()],
            raw_bytes: None,
            last_checked: Instant::now(),
        };
        cache.reload(meta)?;
        Ok(cache)
    }

    fn maybe_refresh(&mut self, meta: &TorrentMeta) -> Result<bool, String> {
        if !self.path.as_os_str().is_empty()
            && self.last_checked.elapsed() >= Self::REFRESH_INTERVAL
        {
            self.reload(meta)
        } else {
            Ok(false)
        }
    }

    fn selected_now(&self, piece_index: usize) -> bool {
        if self.path.as_os_str().is_empty() {
            return true;
        }
        self.selected.get(piece_index).copied().unwrap_or(false)
    }

    fn is_selected(&mut self, meta: &TorrentMeta, piece_index: usize) -> Result<bool, String> {
        if self.path.as_os_str().is_empty() {
            return Ok(true);
        }
        let _ = self.maybe_refresh(meta)?;
        Ok(self.selected.get(piece_index).copied().unwrap_or(false))
    }

    fn reload(&mut self, meta: &TorrentMeta) -> Result<bool, String> {
        self.last_checked = Instant::now();
        if self.path.as_os_str().is_empty() {
            return Ok(false);
        }
        let mut last_io_err = None;
        let mut encoded = None;
        for attempt in 0..3 {
            match fs::read(self.path) {
                Ok(bytes) => {
                    encoded = Some(bytes);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let changed =
                        self.raw_bytes.take().is_some() || !self.selected.iter().all(|&item| item);
                    if changed {
                        self.selected.fill(true);
                    }
                    return Ok(changed);
                }
                Err(err) => {
                    last_io_err = Some(err);
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }
        let Some(encoded) = encoded else {
            let err = last_io_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "未知 I/O 错误".into());
            return Err(format!("无法读取种子文件选择配置：{err}"));
        };
        if self.raw_bytes.as_deref() == Some(encoded.as_slice()) {
            return Ok(false);
        }
        let next = compute_selected_pieces_from_bytes(meta, &encoded)?;
        let changed = self.selected != next;
        self.selected = next;
        self.raw_bytes = Some(encoded);
        Ok(changed)
    }
}

fn compute_selected_pieces_from_bytes(
    meta: &TorrentMeta,
    encoded: &[u8],
) -> Result<Vec<bool>, String> {
    let selections = serde_json::from_slice::<Vec<TorrentFileSelection>>(encoded)
        .map_err(|err| format!("种子文件选择配置无效：{err}"))?;
    if selections.is_empty() {
        return Ok(vec![true; meta.pieces.len()]);
    }
    let validated = validate_torrent_selection(meta, &selections)?;
    let selected_ranges: Vec<(u64, u64)> = meta
        .files
        .iter()
        .filter(|file| {
            validated
                .iter()
                .any(|selection| selection.index == file.index && selection.selected)
        })
        .map(|file| (file.offset, file.offset.saturating_add(file.size)))
        .collect();
    Ok((0..meta.pieces.len())
        .map(|piece_index| {
            let piece_start = piece_index as u64 * meta.piece_length;
            let piece_end = (piece_start + meta.piece_length).min(meta.length);
            selected_ranges
                .iter()
                .any(|&(file_start, file_end)| piece_start < file_end && file_start < piece_end)
        })
        .collect())
}

#[cfg(test)]
fn piece_is_selected(meta: &TorrentMeta, piece_index: usize, selection_path: &Path) -> bool {
    let mut cache = PieceSelectionCache::new(meta, selection_path).unwrap();
    cache.is_selected(meta, piece_index).unwrap()
}

fn note_peer_availability(id: u8, body: &[u8], pieces: &mut [bool]) -> bool {
    match id {
        4 if body.len() >= 4 => {
            let index = be32(&body[..4]) as usize;
            if let Some(available) = pieces.get_mut(index) {
                *available = true;
            }
            false
        }
        5 if body.len() >= pieces.len().div_ceil(8) && !pieces.is_empty() => {
            for (index, available) in pieces.iter_mut().enumerate() {
                let byte = body.get(index / 8).copied().unwrap_or(0);
                *available = byte & (0x80 >> (index % 8)) != 0;
            }
            true
        }
        _ => false,
    }
}

/// Web seed 路径按 piece SHA1 校验下载载荷。HTTP web seed 与 swarm 不同，此前直接
/// 信任服务器内容；这里逐 piece 校验，保证与 swarm 路径一致的数据完整性。
/// `piece_length` 已在 `parse_torrent_file` 被 `MAX_PIECE_LENGTH` 限制，分块分配安全。
fn verify_web_seed_pieces(path: &Path, meta: &TorrentMeta) -> Result<(), String> {
    // Legacy topicless magnets have no authoritative length or piece table.
    if meta.magnet && meta.info_hash.is_empty() && meta.pieces.is_empty() {
        return Ok(());
    }
    let actual_length = fs::metadata(path)
        .map_err(|error| format!("read web seed payload length: {error}"))?
        .len();
    if actual_length != meta.length {
        return Err(format!(
            "web seed payload length mismatch: expected {}, got {actual_length}",
            meta.length
        ));
    }
    let mut file = fs::File::open(path)
        .map_err(|error| format!("open web seed payload for verification: {error}"))?;
    for (index, hash) in meta.pieces.iter().enumerate() {
        let start = index as u64 * meta.piece_length;
        let len = ((meta.length - start).min(meta.piece_length)) as usize;
        if !piece_is_complete(&mut file, start, len, hash) {
            return Err(format!("web seed 内容与种子 piece {index} 的 SHA1 不匹配"));
        }
    }
    Ok(())
}

fn piece_is_complete(file: &mut fs::File, start: u64, len: usize, hash: &[u8; 20]) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut remaining = len;
    let mut buffer = [0u8; 32 * 1024];
    let mut hasher = crate::crypto_lite::Sha1Hasher::new();
    while remaining > 0 {
        let count = remaining.min(buffer.len());
        if file.read_exact(&mut buffer[..count]).is_err() {
            return false;
        }
        hasher.update(&buffer[..count]);
        remaining -= count;
    }
    hasher.finish() == *hash
}

fn send_message(stream: &mut std::net::TcpStream, id: u8, payload: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let len = (payload.len() as u32) + 1;
    stream
        .write_all(&len.to_be_bytes())
        .map_err(|error| error.to_string())?;
    stream.write_all(&[id]).map_err(|error| error.to_string())?;
    stream.write_all(payload).map_err(|error| error.to_string())
}

fn check_torrent_control(control: &Path) -> Result<(), String> {
    match crate::task_control::current(control) {
        Some(crate::task_control::PAUSE) => return Err("paused".into()),
        Some(crate::task_control::CANCEL) => return Err("canceled".into()),
        Some(_) => return Ok(()),
        None => {}
    }
    let command =
        fs::read_to_string(control).map_err(|error| format!("read BT task control: {error}"))?;
    match command.trim() {
        "pause" => Err("paused".into()),
        "cancel" => Err("canceled".into()),
        // 控制文件写入时的瞬时空内容不代表用户请求暂停。
        _ => Ok(()),
    }
}

type PeerMessageReceiver = std::sync::mpsc::Receiver<Result<(u8, Vec<u8>), String>>;

struct PeerReaderState {
    deadline: std::sync::Mutex<Option<Instant>>,
    idle_timeout: Duration,
    stopped: std::sync::atomic::AtomicBool,
}

struct PeerDeadlineSuspend<'a>(&'a PeerMessageReader);

impl Drop for PeerDeadlineSuspend<'_> {
    fn drop(&mut self) {
        self.0.reset_deadline();
    }
}

struct PeerMessageReader {
    receiver: Option<PeerMessageReceiver>,
    shutdown: std::net::TcpStream,
    state: std::sync::Arc<PeerReaderState>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PeerMessageReader {
    #[cfg(test)]
    fn start(stream: &std::net::TcpStream, peer: std::net::SocketAddr) -> Result<Self, String> {
        Self::start_with_idle_timeout(stream, peer, PeerTimeouts::default().reader_idle)
    }

    fn start_with_idle_timeout(
        stream: &std::net::TcpStream,
        peer: std::net::SocketAddr,
        idle_timeout: Duration,
    ) -> Result<Self, String> {
        let mut read_stream = stream.try_clone().map_err(|error| error.to_string())?;
        read_stream
            .set_read_timeout(Some(CONTROL_POLL_SLICE.min(idle_timeout)))
            .map_err(|error| error.to_string())?;
        let shutdown = read_stream.try_clone().map_err(|error| error.to_string())?;
        let state = std::sync::Arc::new(PeerReaderState {
            deadline: std::sync::Mutex::new(Some(Instant::now() + idle_timeout)),
            idle_timeout,
            stopped: std::sync::atomic::AtomicBool::new(false),
        });
        let thread_state = std::sync::Arc::clone(&state);
        // 下载写盘或限速时让 TCP 反压对端，不能把持续到来的 peer 消息无限堆进内存。
        let (sender, receiver) = std::sync::mpsc::sync_channel(8);
        let handle = std::thread::spawn(move || loop {
            if thread_state
                .stopped
                .load(std::sync::atomic::Ordering::Acquire)
            {
                break;
            }
            let message = read_peer_message(&mut read_stream, &thread_state)
                .map_err(|error| format!("peer {peer} message read: {error}"));
            let failed = message.is_err();
            if !failed {
                if let Ok(mut guard) = thread_state.deadline.lock() {
                    if guard.is_some() {
                        *guard = Some(Instant::now() + thread_state.idle_timeout);
                    }
                }
            }
            if sender.send(message).is_err() || failed {
                break;
            }
            if let Ok(mut guard) = thread_state.deadline.lock() {
                if guard.is_some() {
                    *guard = Some(Instant::now() + thread_state.idle_timeout);
                }
            }
        });
        Ok(Self {
            receiver: Some(receiver),
            shutdown,
            state,
            handle: Some(handle),
        })
    }

    fn reset_deadline(&self) {
        if let Ok(mut guard) = self.state.deadline.lock() {
            *guard = Some(Instant::now() + self.state.idle_timeout);
        }
    }

    fn suspend_deadline_guard(&self) -> PeerDeadlineSuspend<'_> {
        if let Ok(mut guard) = self.state.deadline.lock() {
            *guard = None;
        }
        PeerDeadlineSuspend(self)
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<Option<(u8, Vec<u8>)>, String> {
        match self
            .receiver
            .as_ref()
            .ok_or("peer reader stopped")?
            .recv_timeout(timeout)
        {
            Ok(message) => message.map(Some),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("peer reader disconnected".into())
            }
        }
    }
}

impl Drop for PeerMessageReader {
    fn drop(&mut self) {
        // 满队列可能阻塞 send；只关闭 socket 无法唤醒它，必须先标记停止并断开接收端。
        self.state
            .stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.receiver.take();
        let _ = self.shutdown.shutdown(std::net::Shutdown::Both);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_exact_peer_body(
    stream: &mut std::net::TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    while !bytes.is_empty() {
        if stopped.load(std::sync::atomic::Ordering::Acquire) {
            return Err("peer reader stopped".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("peer response timed out".into());
        }
        stream
            .set_read_timeout(Some(remaining.min(CONTROL_POLL_SLICE)))
            .map_err(|e| e.to_string())?;
        match stream.read(bytes) {
            Ok(0) => return Err("truncated peer message".into()),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

fn read_peer_message(
    stream: &mut std::net::TcpStream,
    state: &PeerReaderState,
) -> Result<(u8, Vec<u8>), String> {
    let poll_slice = Duration::from_millis(25).min(state.idle_timeout);
    loop {
        let mut len_buf = [0u8; 4];
        loop {
            if state.stopped.load(std::sync::atomic::Ordering::Acquire) {
                return Err("peer reader stopped".into());
            }
            let current_deadline = state.deadline.lock().ok().and_then(|guard| *guard);
            let slice = if let Some(deadline) = current_deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("peer response timed out".into());
                }
                remaining.min(poll_slice)
            } else {
                CONTROL_POLL_SLICE
            };
            stream
                .set_read_timeout(Some(slice))
                .map_err(|e| e.to_string())?;
            match stream.read(&mut len_buf[..1]) {
                Ok(0) => return Err("truncated peer message".into()),
                Ok(_) => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        let frame_deadline = Instant::now() + Duration::from_secs(15).max(state.idle_timeout);
        read_exact_peer_body(stream, &mut len_buf[1..], frame_deadline, &state.stopped)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            continue; // keep-alive
        }
        if len > 1024 * 1024 {
            return Err("peer message too large".into());
        }
        let mut body = vec![0u8; len];
        read_exact_peer_body(stream, &mut body, frame_deadline, &state.stopped)?;
        return Ok((body[0], body[1..].to_vec()));
    }
}

fn read_exact_controlled(
    stream: &mut std::net::TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
    control: Option<&Path>,
) -> Result<(), String> {
    while !bytes.is_empty() {
        check_optional_control(control)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("peer response timed out".into());
        }
        let slice = if control.is_some_and(|path| !path.as_os_str().is_empty()) {
            remaining.min(CONTROL_POLL_SLICE)
        } else {
            remaining
        };
        stream
            .set_read_timeout(Some(slice))
            .map_err(|e| e.to_string())?;
        match stream.read(bytes) {
            Ok(0) => return Err("truncated peer message".into()),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

fn read_message(
    stream: &mut std::net::TcpStream,
    deadline: Instant,
    control: Option<&Path>,
) -> Result<(u8, Vec<u8>), String> {
    loop {
        let mut len_buf = [0u8; 4];
        read_exact_controlled(stream, &mut len_buf, deadline, control)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            continue; // keep-alive
        }
        if len > 1024 * 1024 {
            return Err("peer message too large".into());
        }
        let mut body = vec![0u8; len];
        read_exact_controlled(stream, &mut body, deadline, control)?;
        return Ok((body[0], body[1..].to_vec()));
    }
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let Ok(byte) = u8::from_str_radix(
                    std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or(""),
                    16,
                ) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

mod bencode {
    use super::BValue;
    use std::collections::BTreeMap;

    pub fn parse(input: &[u8]) -> Result<BValue, String> {
        let (value, rest) = parse_value(input)?;
        if !rest.is_empty() && rest.iter().any(|byte| !byte.is_ascii_whitespace()) {
            return Err("trailing torrent bytes".into());
        }
        Ok(value)
    }

    pub(super) fn parse_value(input: &[u8]) -> Result<(BValue, &[u8]), String> {
        let mut remaining = 262_144;
        parse_value_at_depth(input, 0, &mut remaining)
    }

    fn parse_value_at_depth<'a>(
        input: &'a [u8],
        depth: usize,
        remaining: &mut usize,
    ) -> Result<(BValue, &'a [u8]), String> {
        *remaining = remaining
            .checked_sub(1)
            .ok_or("bencode item limit exceeded")?;
        if depth >= 64 {
            return Err("bencode nesting exceeds 64 levels".into());
        }
        match input.first() {
            Some(b'i') => parse_int(input),
            Some(b'l') => parse_list(input, depth, remaining),
            Some(b'd') => parse_dict(input, depth, remaining),
            Some(b'0'..=b'9') => parse_bytes(input),
            _ => Err("invalid bencode".into()),
        }
    }

    fn parse_int(input: &[u8]) -> Result<(BValue, &[u8]), String> {
        let end = input
            .iter()
            .position(|byte| *byte == b'e')
            .ok_or("truncated int")?;
        let number = std::str::from_utf8(&input[1..end]).map_err(|error| error.to_string())?;
        let digits = number.strip_prefix('-').unwrap_or(number);
        if digits.is_empty()
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
            || digits.len() > 1 && digits.starts_with('0')
            || number == "-0"
        {
            return Err("invalid bencode integer".into());
        }
        let number = number
            .parse()
            .map_err(|_| "bencode integer exceeds supported range")?;
        Ok((BValue::Int(number), &input[end + 1..]))
    }

    fn parse_bytes(input: &[u8]) -> Result<(BValue, &[u8]), String> {
        let colon = input
            .iter()
            .position(|byte| *byte == b':')
            .ok_or("truncated bytes")?;
        if colon == 0
            || (colon > 1 && input[0] == b'0')
            || !input[..colon].iter().all(u8::is_ascii_digit)
        {
            return Err("invalid byte string length".into());
        }
        let len: usize = std::str::from_utf8(&input[..colon])
            .map_err(|error| error.to_string())?
            .parse()
            .map_err(|error: std::num::ParseIntError| error.to_string())?;
        let start = colon + 1;
        // A declared length is attacker-controlled, so `start + len` must not
        // wrap: a torrent carrying `18446744073709551615:` used to overflow
        // (panic in debug, wrap in release), after which the `end > input.len()`
        // guard passed on the wrapped value and `&input[start..end]` panicked
        // with a slice-index error -- crashing the resident Core from a peer's
        // ut_metadata payload or a fetched .torrent.
        let end = start
            .checked_add(len)
            .ok_or_else(|| "byte string length overflows".to_string())?;
        if end > input.len() {
            return Err("truncated byte string".into());
        }
        Ok((BValue::Bytes(input[start..end].to_vec()), &input[end..]))
    }

    fn parse_list<'a>(
        input: &'a [u8],
        depth: usize,
        remaining: &mut usize,
    ) -> Result<(BValue, &'a [u8]), String> {
        let mut rest = &input[1..];
        let mut items = Vec::new();
        while rest.first() != Some(&b'e') {
            let (value, next) = parse_value_at_depth(rest, depth + 1, remaining)?;
            items.push(value);
            rest = next;
        }
        Ok((BValue::List(items), &rest[1..]))
    }

    fn parse_dict<'a>(
        input: &'a [u8],
        depth: usize,
        remaining: &mut usize,
    ) -> Result<(BValue, &'a [u8]), String> {
        let mut rest = &input[1..];
        let mut map = BTreeMap::new();
        while rest.first() != Some(&b'e') {
            let (key, next) = parse_bytes(rest)?;
            let BValue::Bytes(key) = key else {
                return Err("dict key must be bytes".into());
            };
            let (value, next) = parse_value_at_depth(next, depth + 1, remaining)?;
            if map.insert(key, value).is_some() {
                return Err("duplicate bencode dictionary key".into());
            }
            rest = next;
        }
        Ok((BValue::Dict(map), &rest[1..]))
    }
}

#[derive(Debug)]
enum BValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BValue>),
    Dict(std::collections::BTreeMap<Vec<u8>, BValue>),
}

impl BValue {
    fn as_dict(&self) -> Option<&std::collections::BTreeMap<Vec<u8>, BValue>> {
        match self {
            Self::Dict(map) => Some(map),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Bytes(bytes) => std::str::from_utf8(bytes).ok(),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    fn as_list(&self) -> Option<&[BValue]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adversarial_bencode_mutations_and_truncations_return_without_panicking() {
        for seed in [
            &b"d4:infod6:lengthi0e4:name4:demoee"[..],
            &b"d5:filesld6:lengthi2e4:pathl1:aeed6:lengthi0e4:pathl1:beeee"[..],
            &b"d1:ali-9223372036854775808e0:ee"[..],
        ] {
            for end in 0..=seed.len() {
                let _ = parse_torrent_file(&seed[..end]);
            }
            for at in 0..seed.len() {
                for byte in [0, 0xff, b'i', b'l', b'd', b':', b'e', b'9'] {
                    let mut input = seed.to_vec();
                    input[at] = byte;
                    let _ = parse_torrent_file(&input);
                }
            }
        }
        for depth in 64..=128 {
            let input = format!("{}i0e{}", "d1:k".repeat(depth), "e".repeat(depth));
            assert!(bencode::parse(input.as_bytes()).is_err());
        }
        assert!(bencode::parse(b"d1:ai0e1:ai1ee").is_err());
    }

    #[test]
    fn adversarial_torrent_file_map_rejects_dropped_components_and_missing_offsets() {
        for files in [
            "d6:lengthi1e4:pathl2:..1:aee",
            "d6:lengthi1ee",
            "d6:lengthi-1e4:pathl1:aee",
            "d6:lengthi1e4:pathl1:aeei2e",
            "d6:lengthi1e4:pathl1:aeed6:lengthi1e4:pathl1:Aee",
            "d6:lengthi1e4:pathl3:a/bee",
            "d6:lengthi1e4:pathl1:aeed6:lengthi1e4:pathl1:A1:bee",
        ] {
            let bytes = format!("d5:filesl{files}ee");
            let value = bencode::parse(bytes.as_bytes()).unwrap();
            assert!(torrent_files(value.as_dict()).is_err(), "{files}");
        }
        let value = bencode::parse(b"d5:filesld6:lengthi0e4:pathl5:emptyeed6:lengthi3e4:pathl1:aeed6:lengthi2e4:pathl1:beeee").unwrap();
        let files = torrent_files(value.as_dict()).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[1].offset, 0);
        assert_eq!(files[2].offset, 3);
    }

    #[test]
    fn adversarial_short_torrent_payload_preserves_all_existing_files() {
        let root = std::env::temp_dir().join(format!("hls-torrent-short-{}", std::process::id()));
        let payload = root.join("payload");
        let destination = root.join("published");
        fs::create_dir_all(&destination).unwrap();
        fs::write(&payload, b"ab").unwrap();
        fs::write(destination.join("one.bin"), b"old-one").unwrap();
        fs::write(destination.join("two.bin"), b"old-two").unwrap();
        let meta = TorrentMeta {
            name: "demo".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: String::new(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 16,
            pieces: Vec::new(),
            length: 4,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "one.bin".into(),
                    size: 2,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "two.bin".into(),
                    size: 2,
                    offset: 2,
                },
            ],
        };
        assert!(publish_torrent_directory(
            &payload,
            &destination,
            Path::new(""),
            &meta,
            &[],
            true,
            |_, _| Ok(())
        )
        .is_err());
        assert_eq!(fs::read(destination.join("one.bin")).unwrap(), b"old-one");
        assert_eq!(fs::read(destination.join("two.bin")).unwrap(), b"old-two");
        #[cfg(windows)]
        {
            let outside = root.join("outside");
            let junction = destination.join("linked");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("out.bin"), b"old-outside").unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&outside)
                .status()
                .unwrap();
            assert!(status.success());
            let linked = TorrentMeta {
                files: vec![TorrentFileEntry {
                    index: 0,
                    path: "linked/out.bin".into(),
                    size: 2,
                    offset: 0,
                }],
                ..meta
            };
            assert!(publish_torrent_directory(
                &payload,
                &destination,
                Path::new(""),
                &linked,
                &[],
                true,
                |_, _| Ok(())
            )
            .is_err());
            assert_eq!(fs::read(outside.join("out.bin")).unwrap(), b"old-outside");
            fs::remove_dir(junction).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn adversarial_torrent_paths_reject_windows_prefixes_and_aliases() {
        for path in [
            "C:/outside.bin",
            "C:outside.bin",
            "safe/file:stream",
            "safe/.. /outside.bin",
            "NUL.txt",
            "safe/COM¹.log",
        ] {
            assert!(!torrent_path_is_safe(path), "{path}");
        }
        assert!(torrent_path_is_safe("中文/影片.mp4"));
    }

    #[test]
    fn adversarial_bencode_rejects_excessive_nesting_and_invalid_integers() {
        let nested = format!("{}i1e{}", "l".repeat(128), "e".repeat(128));
        assert!(bencode::parse(nested.as_bytes()).is_err());
        let normal = format!("{}i1e{}", "l".repeat(16), "e".repeat(16));
        assert!(bencode::parse(normal.as_bytes()).is_ok());
        for value in ["ie", "iabce", "i9223372036854775808e", "i-0e", "i01e"] {
            assert!(bencode::parse(value.as_bytes()).is_err(), "{value}");
        }
    }

    #[test]
    fn adversarial_torrent_total_length_cannot_overflow() {
        let mut bytes = b"d4:infod5:filesl".to_vec();
        for name in ['a', 'b', 'c'] {
            bytes.extend_from_slice(format!("d6:lengthi{}e4:pathl1:{name}ee", i64::MAX).as_bytes());
        }
        bytes.extend_from_slice(b"e4:name4:demo12:piece lengthi1e6:pieces0:ee");
        assert!(parse_torrent_file(&bytes).is_err());
    }

    #[test]
    fn adversarial_info_hash_ignores_embedded_key_text_in_comments() {
        let info = b"d6:lengthi0e4:name4:demo12:piece lengthi1e6:pieces0:e";
        let mut bytes = b"d7:comment6:4:info4:info".to_vec();
        bytes.extend_from_slice(info);
        bytes.push(b'e');
        assert_eq!(
            parse_torrent_file(&bytes).unwrap().info_hash,
            crate::crypto_lite::sha1_hex(info)
        );
    }

    fn benc_str(value: &str) -> Vec<u8> {
        let mut out = format!("{}:", value.len()).into_bytes();
        out.extend_from_slice(value.as_bytes());
        out
    }

    #[test]
    fn hash_bound_magnet_cannot_fall_back_to_unverified_bytes() {
        let error = transfer_torrent(
            "magnet:?xt=urn:btih:invalid&ws=http://127.0.0.1:1/a",
            Path::new(""),
            Path::new(""),
            &Default::default(),
            "",
            TorrentOptions::default(),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(error.contains("info_hash"), "{error}");
    }

    #[test]
    fn torrent_rejects_unsafe_single_file_and_wide_bencode() {
        assert!(parse_torrent_file(b"d4:infod6:lengthi0e4:name3:NULee").is_err());
        let mut wide = vec![b'l'];
        wide.extend_from_slice(&b"0:".repeat(262_144));
        wide.push(b'e');
        assert!(bencode::parse(&wide).unwrap_err().contains("item limit"));
        assert!(parse_magnet("magnet:?xt=urn:unsupported:test&ws=https://cdn.test/a").is_err());
    }

    #[test]
    fn magnet_extracts_web_seed_and_hash() {
        let meta =
            parse_magnet("magnet:?xt=urn:btih:abc123&dn=Demo&ws=http://cdn.test/file.bin").unwrap();
        assert_eq!(meta.name, "Demo");
        assert_eq!(meta.web_seeds, vec!["http://cdn.test/file.bin"]);
        assert_eq!(meta.info_hash, "abc123");
        let filtered = parse_magnet(
            "magnet:?xt=urn:btih:abc123&ws=javascript:alert(1)&ws=http://cdn.test/ok.bin",
        )
        .unwrap();
        assert_eq!(filtered.web_seeds, vec!["http://cdn.test/ok.bin"]);
    }

    #[test]
    fn torrent_rejects_unsafe_piece_metadata() {
        let hash = [0u8; 20];
        let mut oversized = format!(
            "d4:infod6:lengthi1e4:name4:demo12:piece lengthi{}e6:pieces20:",
            MAX_PIECE_LENGTH + 1
        )
        .into_bytes();
        oversized.extend_from_slice(&hash);
        oversized.extend_from_slice(b"ee");
        assert!(parse_torrent_file(&oversized)
            .unwrap_err()
            .contains("piece length"));

        let mut lengthless =
            b"d4:infod6:lengthi0e4:name4:demo12:piece lengthi1e6:pieces20:".to_vec();
        lengthless.extend_from_slice(&hash);
        lengthless.extend_from_slice(b"ee");
        assert!(parse_torrent_file(&lengthless)
            .unwrap_err()
            .contains("without payload length"));
    }

    #[test]
    fn web_seed_verification_rejects_corruption_and_extra_bytes() {
        let dir = std::env::temp_dir().join(format!("hls-web-seed-verify-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("payload");
        let payload = b"verified";
        let meta = TorrentMeta {
            name: "demo".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: String::new(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: payload.len() as u64,
            pieces: vec![crate::crypto_lite::sha1(payload)],
            length: payload.len() as u64,
            files: Vec::new(),
        };

        fs::write(&path, payload).unwrap();
        verify_web_seed_pieces(&path, &meta).unwrap();
        fs::write(&path, b"corrupt!").unwrap();
        assert!(verify_web_seed_pieces(&path, &meta)
            .unwrap_err()
            .contains("SHA1"));
        fs::write(&path, b"verified!").unwrap();
        assert!(verify_web_seed_pieces(&path, &meta)
            .unwrap_err()
            .contains("length mismatch"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn torrent_selection_rejects_escape_and_requires_one_file() {
        let meta = TorrentMeta {
            name: "demo".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: String::new(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 16,
            pieces: Vec::new(),
            length: 5,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "one.bin".into(),
                    size: 3,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "dir/two.bin".into(),
                    size: 2,
                    offset: 3,
                },
            ],
        };
        let all = validate_torrent_selection(&meta, &[]).unwrap();
        assert_eq!(all.len(), 2);
        assert!(validate_torrent_selection(
            &meta,
            &[TorrentFileSelection {
                index: 9,
                path: "missing".into(),
                selected: true
            }]
        )
        .is_err());
        assert!(validate_torrent_selection(
            &meta,
            &[TorrentFileSelection {
                index: 0,
                path: "../escape".into(),
                selected: true
            }]
        )
        .is_err());
        assert!(validate_torrent_selection(
            &meta,
            &[TorrentFileSelection {
                index: 0,
                path: "one.bin".into(),
                selected: false
            }]
        )
        .is_err());

        let expected_second = vec![
            TorrentFileSelection {
                index: 0,
                path: "one.bin".into(),
                selected: false,
            },
            TorrentFileSelection {
                index: 1,
                path: "dir/two.bin".into(),
                selected: true,
            },
        ];
        assert_eq!(
            validate_torrent_selection(
                &meta,
                &[
                    TorrentFileSelection {
                        index: 1,
                        path: "dir/two.bin".into(),
                        selected: true,
                    },
                    TorrentFileSelection {
                        index: 0,
                        path: "one.bin".into(),
                        selected: false,
                    },
                ],
            )
            .unwrap(),
            expected_second
        );
        assert_eq!(
            validate_torrent_selection(
                &meta,
                &[TorrentFileSelection {
                    index: 1,
                    path: "dir/two.bin".into(),
                    selected: true,
                }],
            )
            .unwrap(),
            expected_second
        );
    }

    #[test]
    fn select_all_rejects_a_backslash_traversal_component() {
        // "Select everything" used to skip validation entirely, and
        // `torrent_files` only drops components that are exactly "..", so a
        // single component carrying the traversal survived into
        // `destination.join(path.replace('/', MAIN_SEPARATOR_STR))`.
        let hostile = TorrentMeta {
            name: "hostile".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: String::new(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 16,
            pieces: Vec::new(),
            length: 1,
            files: vec![TorrentFileEntry {
                index: 0,
                path: "..\\..\\Windows\\Temp\\evil.exe".into(),
                size: 1,
                offset: 0,
            }],
        };
        let error = validate_torrent_selection(&hostile, &[]).unwrap_err();
        assert!(error.contains("种子文件路径无效"), "{error}");
        assert!(error.contains("evil.exe"), "{error}");

        let clean = TorrentMeta {
            files: vec![TorrentFileEntry {
                index: 0,
                path: "dir/one.bin".into(),
                size: 1,
                offset: 0,
            }],
            ..hostile
        };
        assert_eq!(validate_torrent_selection(&clean, &[]).unwrap().len(), 1);
    }

    #[test]
    fn bencode_rejects_a_declared_length_that_overflows_the_slice_index() {
        // The declared length comes off the wire as a usize; `start + len` used
        // to wrap, after which the `end > input.len()` guard passed on the
        // wrapped value and `&input[start..end]` panicked.
        assert_eq!(
            bencode::parse_value(b"18446744073709551615:x").unwrap_err(),
            "byte string length overflows"
        );
        // A merely oversized (non-wrapping) length still fails as truncated.
        assert_eq!(
            bencode::parse_value(b"999:x").unwrap_err(),
            "truncated byte string"
        );
    }

    #[test]
    fn selected_files_materialize_without_unselected_paths() {
        let root = std::env::temp_dir().join(format!("hls-torrent-select-{}", std::process::id()));
        let payload = root.join("payload");
        let destination = root.join("published");
        fs::create_dir_all(&root).unwrap();
        fs::write(&payload, b"abcde").unwrap();
        let meta = TorrentMeta {
            name: "demo".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: String::new(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 16,
            pieces: Vec::new(),
            length: 5,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "one.bin".into(),
                    size: 3,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "dir/two.bin".into(),
                    size: 2,
                    offset: 3,
                },
            ],
        };
        let (_, total) = publish_torrent_directory(
            &payload,
            &destination,
            Path::new(""),
            &meta,
            &[TorrentFileSelection {
                index: 1,
                path: "dir/two.bin".into(),
                selected: true,
            }],
            true,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(total, 2);
        assert_eq!(fs::read(destination.join("dir/two.bin")).unwrap(), b"de");
        assert!(!destination.join("one.bin").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn magnet_exact_source_uses_only_matching_torrent_metadata() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let mut info = b"d6:lengthi3e4:name8:file.bin12:piece lengthi16e6:pieces20:".to_vec();
        info.extend(crate::crypto_lite::sha1(b"abc"));
        info.push(b'e');
        let hash = crate::crypto_lite::sha1_hex(&info);
        let mut torrent = b"d4:info".to_vec();
        torrent.extend(info);
        torrent.push(b'e');
        let mut mismatched = torrent.clone();
        let name = mismatched
            .windows(8)
            .position(|part| part == b"file.bin")
            .unwrap();
        mismatched[name] = b'X';

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for (status, body) in [
                ("200 OK", mismatched),
                ("404 Not Found", vec![]),
                ("200 OK", torrent.clone()),
                ("200 OK", torrent),
                ("200 OK", b"abc".to_vec()),
                ("404 Not Found", vec![]),
            ] {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let url = format!("magnet:?xt=urn:btih:{hash}&xs={base}/wrong&xs={base}/missing&xs={base}/valid&ws={base}/wrong&ws={base}/file.bin");
        let meta = probe_torrent_source(&url, &Default::default(), "", false).unwrap();
        assert_eq!(meta.name, "file.bin");
        assert_eq!(meta.info_hash, hash);
        assert_eq!(meta.web_seeds, vec![format!("{base}/file.bin")]);
        assert_eq!(meta.pieces, vec![crate::crypto_lite::sha1(b"abc")]);

        let probe = |query: &str| probe_torrent_source(query, &Default::default(), "", false);
        let inferred = probe(&format!(
            "magnet:?xs={base}/seed.torrent&ws={base}/file.bin"
        ))
        .unwrap();
        assert_eq!(inferred.info_hash, hash);
        assert_eq!(inferred.web_seeds, vec![format!("{base}/file.bin")]);
        let legacy = probe(&format!("magnet:?xs={base}/file.bin")).unwrap();
        assert_eq!(legacy.web_seeds, vec![format!("{base}/file.bin")]);
        assert!(probe(&format!("magnet:?xs={base}/missing.TORRENT?token=1")).is_err());
        worker.join().unwrap();
        let invalid = parse_magnet(&format!("magnet:?xt=urn:btih:bad&xs={base}/valid")).unwrap();
        assert!(invalid.web_seeds.is_empty());
    }

    #[test]
    fn magnet_keeps_peer_hints() {
        let meta = parse_magnet(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&x.pe=10.0.0.8:6881",
        )
        .unwrap();
        assert_eq!(meta.hint_peers, vec!["10.0.0.8:6881"]);
        assert_eq!(
            resolve_hint_peers(&meta.hint_peers)[0].to_string(),
            "10.0.0.8:6881"
        );
        assert!(!DEFAULT_TRACKERS.is_empty());
    }

    #[test]
    fn krpc_get_peers_roundtrip_compact_values_and_nodes() {
        let node_id = [1u8; 20];
        let info_hash = [2u8; 20];
        let query = krpc_get_peers_query(b"aa", &node_id, &info_hash);
        let parsed = bencode::parse(&query).unwrap();
        let dict = parsed.as_dict().unwrap();
        assert_eq!(
            dict.get(b"q".as_ref()).and_then(BValue::as_str),
            Some("get_peers")
        );
        let compact = vec![10, 0, 0, 1, 0x1A, 0xE1];
        let mut node = vec![0u8; 20];
        node.extend_from_slice(&[192, 168, 1, 9, 0x1A, 0xE9]);
        let mut reply = b"d1:rd2:id20:".to_vec();
        reply.extend_from_slice(&node_id);
        reply.extend_from_slice(b"5:nodes26:");
        reply.extend_from_slice(&node);
        reply.extend_from_slice(b"6:valuesl6:");
        reply.extend_from_slice(&compact);
        reply.extend_from_slice(b"ee1:t2:aa1:y1:re");
        let (peers, nodes) = parse_krpc_peers(&reply);
        assert_eq!(peers[0].to_string(), "10.0.0.1:6881");
        assert_eq!(nodes[0].to_string(), "192.168.1.9:6889");
    }

    #[test]
    fn canonicalizes_hex_and_base32_info_hash() {
        assert_eq!(
            canonical_info_hash("0123456789abcdef0123456789abcdef01234567").as_deref(),
            Some("0123456789ABCDEF0123456789ABCDEF01234567")
        );
        let decoded = decode_base32("MFRGGZDFMZTWQ2LK").unwrap();
        assert!(!decoded.is_empty());
        let base32_ih = "AEDCRPJRJ5P233W7AEYTKT3MNYYS4U5H";
        assert_eq!(decode_info_hash(base32_ih).unwrap().len(), 20);
        let magnet = parse_magnet(&format!(
            "magnet:?xt=urn:btih:{base32_ih}&dn=%E4%B8%AD%E6%96%87+%E6%B5%8B%E8%AF%95.mp4"
        ))
        .unwrap();
        assert_eq!(magnet.name, "中文 测试.mp4");
    }

    #[test]
    fn watch_folder_reports_new_torrent_once() {
        let dir = std::env::temp_dir().join(format!("hls-watch-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let torrent = dir.join("demo.torrent");
        fs::write(&torrent, b"d4:infod4:name4:demeee").unwrap();
        let mut watch = TorrentWatch::default();
        let first = watch.scan(&dir).unwrap();
        assert_eq!(first.len(), 1);
        assert!(watch.scan(&dir).unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn watch_folder_prime_records_existing_without_reporting() {
        let dir = std::env::temp_dir().join(format!("hls-watch-prime-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("old.torrent");
        fs::write(&existing, b"d4:infod4:name3:oldeee").unwrap();
        let mut watch = TorrentWatch::default();
        watch.prime(&dir).unwrap();
        assert!(watch.scan(&dir).unwrap().is_empty());
        let fresh = dir.join("new.torrent");
        fs::write(&fresh, b"d4:infod4:name3:neweee").unwrap();
        let reported = watch.scan(&dir).unwrap();
        assert_eq!(reported, vec![fresh]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn torrent_file_hashes_info_dict() {
        let mut bytes = b"d".to_vec();
        bytes.extend(benc_str("announce"));
        bytes.extend(benc_str("http://tracker.test/announce"));
        bytes.extend(benc_str("info"));
        bytes.push(b'd');
        bytes.extend(benc_str("length"));
        bytes.extend(b"i0e");
        bytes.extend(benc_str("name"));
        bytes.extend(benc_str("demo"));
        bytes.extend(b"ee");
        let meta = parse_torrent_file(&bytes).unwrap();
        assert_eq!(meta.name, "demo");
        assert_eq!(
            meta.info_hash,
            crate::crypto_lite::sha1_hex(b"d6:lengthi0e4:name4:demoe")
        );
    }

    #[test]
    fn compact_peers_decode_six_byte_rows() {
        let mut reply = b"d5:peers6:".to_vec();
        reply.extend_from_slice(&[10, 0, 0, 1, 0x1A, 0xE1, b'e']);
        let peers = parse_compact_peers(&reply);
        assert!(parse_compact_peers(b"d14:failure reason4:busye").is_empty());
        assert!(parse_compact_peers(b"server error").is_empty());
        assert_eq!(peers[0].to_string(), "10.0.0.1:6881");
    }

    #[test]
    fn swarm_fetches_verified_piece_from_loopback_peer() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let payload = b"hello-swarm-piece";
        let hash = crate::crypto_lite::sha1(payload);
        let mut torrent = format!(
            "d8:announce17:http://127.0.0.1/4:infod6:lengthi{}e4:name4:demo12:piece lengthi{}e6:pieces20:",
            payload.len(),
            payload.len()
        )
        .into_bytes();
        torrent.extend_from_slice(&hash);
        torrent.extend_from_slice(b"ee");
        let meta = parse_torrent_file(&torrent).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hs = [0u8; 68];
            stream.read_exact(&mut hs).unwrap();
            stream.write_all(&hs).unwrap();
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            loop {
                let mut header = [0u8; 4];
                stream.read_exact(&mut header).unwrap();
                let len = u32::from_be_bytes(header) as usize;
                let mut msg = vec![0u8; len];
                stream.read_exact(&mut msg).unwrap();
                if msg.first() == Some(&6) {
                    let mut body = vec![7u8];
                    body.extend_from_slice(&0u32.to_be_bytes());
                    body.extend_from_slice(&0u32.to_be_bytes());
                    body.extend_from_slice(payload);
                    stream
                        .write_all(&(body.len() as u32).to_be_bytes())
                        .unwrap();
                    stream.write_all(&body).unwrap();
                    return;
                }
            }
        });
        let dir = std::env::temp_dir().join(format!("hls-swarm-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("demo.bin");
        let control = dir.join("control");
        fs::write(&control, "run").unwrap();
        let mut extra_peers = Vec::new();
        let mut telemetry = TorrentTelemetry::default();
        download_from_peer_ex_with_telemetry(
            addr,
            &meta,
            &output,
            &control,
            &mut extra_peers,
            &mut telemetry,
            &mut |_| {},
            Path::new(""),
        )
        .unwrap();
        assert_eq!(fs::read(&output).unwrap(), payload);
        let progress: serde_json::Value =
            serde_json::from_slice(&fs::read(progress_path(&output)).unwrap()).unwrap();
        assert_eq!(progress["downloaded"], payload.len() as u64);
        assert_eq!(progress["total"], payload.len() as u64);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn swarm_uses_peer_bitfield_to_skip_unavailable_piece() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let payload = b"piece-zero-piece-one";
        let piece_length = 16usize;
        let pieces = payload
            .chunks(piece_length)
            .map(crate::crypto_lite::sha1)
            .collect::<Vec<_>>();
        let meta = TorrentMeta {
            name: "bitfield-selection".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: piece_length as u64,
            pieces,
            length: payload.len() as u64,
            files: vec![TorrentFileEntry {
                index: 0,
                path: "payload.bin".into(),
                size: payload.len() as u64,
                offset: 0,
            }],
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_payload = payload.to_vec();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut handshake = [0u8; 68];
            stream.read_exact(&mut handshake).unwrap();
            stream.write_all(&handshake).unwrap();
            // This peer owns only piece 1 (bit 1 in the bitfield).
            stream.write_all(&2u32.to_be_bytes()).unwrap();
            stream.write_all(&[5u8, 0x40]).unwrap();
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            loop {
                let mut header = [0u8; 4];
                if stream.read_exact(&mut header).is_err() {
                    return;
                }
                let len = u32::from_be_bytes(header) as usize;
                let mut message = vec![0u8; len];
                if stream.read_exact(&mut message).is_err() || message.is_empty() {
                    return;
                }
                if message[0] != 6 {
                    continue;
                }
                let index = be32(&message[1..5]) as usize;
                assert_eq!(
                    index, 1,
                    "client requested a piece absent from the bitfield"
                );
                let begin = be32(&message[5..9]) as usize;
                let block = be32(&message[9..13]) as usize;
                let start = index * piece_length + begin;
                let mut response = vec![7u8];
                response.extend_from_slice(&(index as u32).to_be_bytes());
                response.extend_from_slice(&(begin as u32).to_be_bytes());
                response.extend_from_slice(&server_payload[start..start + block]);
                stream
                    .write_all(&(response.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(&response).unwrap();
                return;
            }
        });
        let dir = std::env::temp_dir().join(format!(
            "hls-swarm-bitfield-selection-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("payload.bin");
        let control = dir.join("control");
        fs::write(&control, "run").unwrap();
        // Piece 0 is already present; the transfer must request only piece 1.
        fs::write(&output, &payload[..piece_length]).unwrap();
        let mut extra_peers = Vec::new();
        let mut telemetry = TorrentTelemetry::default();
        download_from_peer_ex_with_telemetry(
            addr,
            &meta,
            &output,
            &control,
            &mut extra_peers,
            &mut telemetry,
            &mut |_| {},
            Path::new(""),
        )
        .unwrap();
        assert_eq!(fs::read(&output).unwrap(), payload);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ut_pex_decodes_added_compact_peers() {
        let mut payload = b"d5:added6:".to_vec();
        payload.extend_from_slice(&[10, 0, 0, 2, 0x1A, 0xE1]);
        payload.push(b'e');
        let peers = parse_ut_pex(&payload);
        assert_eq!(peers[0].to_string(), "10.0.0.2:6881");
    }

    #[test]
    fn peer_reader_stops_with_an_unconsumed_message_burst() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let reader = PeerMessageReader::start(&client, listener.local_addr().unwrap()).unwrap();
        for _ in 0..128 {
            send_message(&mut peer, 1, &[]).unwrap();
        }
        assert_eq!(
            reader.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some((1, Vec::new()))
        );
        let (finished, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            drop(reader);
            finished.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(5))
            .expect("peer teardown blocked on its receive queue");
        worker.join().unwrap();
    }

    #[test]
    fn swarm_skips_already_hashed_piece() {
        let payload = b"already-on-disk!";
        let hash = crate::crypto_lite::sha1(payload);
        let mut torrent = format!(
            "d8:announce17:http://127.0.0.1/4:infod6:lengthi{}e4:name4:demo12:piece lengthi{}e6:pieces20:",
            payload.len(),
            payload.len()
        )
        .into_bytes();
        torrent.extend_from_slice(&hash);
        torrent.extend_from_slice(b"ee");
        let meta = parse_torrent_file(&torrent).unwrap();
        assert_eq!(meta.length, payload.len() as u64);
        assert_eq!(meta.pieces[0], hash);
        let dir = std::env::temp_dir().join(format!("hls-swarm-resume-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("demo.bin");
        fs::write(&output, payload).unwrap();
        let control = dir.join("control");
        fs::write(&control, "run").unwrap();
        let dummy = "127.0.0.1:1".parse().unwrap();
        let mut extra_peers = Vec::new();
        let mut telemetry = TorrentTelemetry::default();
        download_from_peer_ex_with_telemetry(
            dummy,
            &meta,
            &output,
            &control,
            &mut extra_peers,
            &mut telemetry,
            &mut |_| {},
            Path::new(""),
        )
        .unwrap();
        assert_eq!(fs::read(&output).unwrap(), payload);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn multifile_swarm_resumes_without_refetching_and_materializes_selection() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        fn serve(
            listener: TcpListener,
            payload: Vec<u8>,
            piece_length: usize,
            stop_before_piece: Option<u32>,
            requested: mpsc::Sender<Vec<u32>>,
        ) {
            let (mut stream, _) = listener.accept().unwrap();
            let mut handshake = [0u8; 68];
            stream.read_exact(&mut handshake).unwrap();
            stream.write_all(&handshake).unwrap();
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            let mut indexes = Vec::new();
            loop {
                let mut header = [0u8; 4];
                if stream.read_exact(&mut header).is_err() {
                    let _ = requested.send(indexes);
                    return;
                }
                let len = u32::from_be_bytes(header) as usize;
                let mut message = vec![0u8; len];
                if stream.read_exact(&mut message).is_err() {
                    let _ = requested.send(indexes);
                    return;
                }
                if message.first() != Some(&6) || message.len() < 13 {
                    continue;
                }
                let index = be32(&message[1..5]);
                indexes.push(index);
                if stop_before_piece == Some(index) {
                    requested.send(indexes).unwrap();
                    return;
                }
                let begin = be32(&message[5..9]) as usize;
                let block = be32(&message[9..13]) as usize;
                let start = index as usize * piece_length + begin;
                let end = (start + block).min(payload.len());
                let mut body = vec![7u8];
                body.extend_from_slice(&index.to_be_bytes());
                body.extend_from_slice(&(begin as u32).to_be_bytes());
                body.extend_from_slice(&payload[start..end]);
                stream
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(&body).unwrap();
                if end == payload.len() {
                    requested.send(indexes).unwrap();
                    return;
                }
            }
        }

        let payload = b"alphaBRAVO-charlie-DELTA".to_vec();
        let piece_length = 8usize;
        let pieces = payload
            .chunks(piece_length)
            .map(crate::crypto_lite::sha1)
            .collect::<Vec<_>>();
        let meta = TorrentMeta {
            name: "resume-selection".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: piece_length as u64,
            pieces,
            length: payload.len() as u64,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "keep/alpha.bin".into(),
                    size: 5,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "skip/bravo.bin".into(),
                    size: 6,
                    offset: 5,
                },
                TorrentFileEntry {
                    index: 2,
                    path: "keep/charlie-delta.bin".into(),
                    size: payload.len() as u64 - 11,
                    offset: 11,
                },
            ],
        };
        let root = std::env::temp_dir().join(format!(
            "hls-swarm-multifile-resume-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.part");
        let control = root.join("control");
        fs::write(&control, "run").unwrap();

        let first_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_addr = first_listener.local_addr().unwrap();
        let (first_tx, first_rx) = mpsc::channel();
        let first_payload = payload.clone();
        std::thread::spawn(move || {
            serve(
                first_listener,
                first_payload,
                piece_length,
                Some(1),
                first_tx,
            )
        });
        let mut extra_peers = Vec::new();
        let mut telemetry = TorrentTelemetry::default();
        assert!(download_from_peer_ex_with_telemetry(
            first_addr,
            &meta,
            &output,
            &control,
            &mut extra_peers,
            &mut telemetry,
            &mut |_| {},
            Path::new(""),
        )
        .is_err());
        assert_eq!(first_rx.recv().unwrap(), vec![0, 1]);
        assert_eq!(
            &fs::read(&output).unwrap()[..piece_length],
            &payload[..piece_length]
        );

        let second_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let second_addr = second_listener.local_addr().unwrap();
        let (second_tx, second_rx) = mpsc::channel();
        let second_payload = payload.clone();
        std::thread::spawn(move || {
            serve(
                second_listener,
                second_payload,
                piece_length,
                None,
                second_tx,
            )
        });
        let mut extra_peers = Vec::new();
        let mut telemetry = TorrentTelemetry::default();
        download_from_peer_ex_with_telemetry(
            second_addr,
            &meta,
            &output,
            &control,
            &mut extra_peers,
            &mut telemetry,
            &mut |_| {},
            Path::new(""),
        )
        .unwrap();
        assert_eq!(second_rx.recv().unwrap(), vec![1, 2]);
        assert_eq!(fs::read(&output).unwrap(), payload);

        let destination = root.join("published");
        let selected = [
            TorrentFileSelection {
                index: 0,
                path: "keep/alpha.bin".into(),
                selected: true,
            },
            TorrentFileSelection {
                index: 2,
                path: "keep/charlie-delta.bin".into(),
                selected: true,
            },
        ];
        let (_, written) = publish_torrent_directory(
            &output,
            &destination,
            Path::new(""),
            &meta,
            &selected,
            true,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(written, meta.files[0].size + meta.files[2].size);
        assert_eq!(
            fs::read(destination.join("keep/alpha.bin")).unwrap(),
            b"alpha"
        );
        assert_eq!(
            fs::read(destination.join("keep/charlie-delta.bin")).unwrap(),
            &payload[11..]
        );
        assert!(!destination.join("skip/bravo.bin").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn udp_tracker_url_and_connect_packet() {
        assert_eq!(
            parse_udp_tracker("udp://tracker.example:1337/announce"),
            Some(("tracker.example".into(), 1337))
        );
        let packet = udp_connect_request(0xAABBCCDD);
        assert_eq!(&packet[..8], &0x0417_2710_1980_u64.to_be_bytes());
        assert_eq!(&packet[8..12], &0u32.to_be_bytes());
        assert_eq!(&packet[12..], &0xAABBCCDDu32.to_be_bytes());
    }

    #[test]
    fn ut_metadata_rebuilds_info_from_loopback_peer() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let payload = b"hello-metadata";
        let hash = crate::crypto_lite::sha1(payload);
        let mut info = format!(
            "d6:lengthi{}e4:name4:demo12:piece lengthi{}e6:pieces20:",
            payload.len(),
            payload.len()
        )
        .into_bytes();
        info.extend_from_slice(&hash);
        info.push(b'e');
        let info_hash = crate::crypto_lite::sha1_hex(&info);
        let magnet = parse_magnet(&format!(
            "magnet:?xt=urn:btih:{info_hash}&dn=Demo&tr=http://127.0.0.1/announce"
        ))
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = info.clone();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hs = [0u8; 68];
            stream.read_exact(&mut hs).unwrap();
            stream.write_all(&hs).unwrap();
            let mut handshake = Vec::from(*b"d1:md11:ut_metadatai3ee13:metadata_sizei");
            handshake.extend_from_slice(format!("{}ee", served.len()).as_bytes());
            let mut msg = vec![20u8, 0];
            msg.extend_from_slice(&handshake);
            stream.write_all(&(msg.len() as u32).to_be_bytes()).unwrap();
            stream.write_all(&msg).unwrap();
            loop {
                let mut header = [0u8; 4];
                if stream.read_exact(&mut header).is_err() {
                    return;
                }
                let len = u32::from_be_bytes(header) as usize;
                let mut body = vec![0u8; len];
                if stream.read_exact(&mut body).is_err() {
                    return;
                }
                if body.first() != Some(&20) || body.get(1) != Some(&3) {
                    continue;
                }
                let mut reply = vec![20u8, 1];
                reply.extend_from_slice(b"d8:msg_typei1e5:piecei0ee");
                reply.extend_from_slice(&served);
                stream
                    .write_all(&(reply.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(&reply).unwrap();
                return;
            }
        });
        let parsed = fetch_ut_metadata_from_peer(addr, &magnet, &mut Vec::new(), None).unwrap();
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.length, payload.len() as u64);
        assert_eq!(parsed.pieces.len(), 1);
        assert_eq!(
            parsed.info_hash.to_ascii_uppercase(),
            info_hash.to_ascii_uppercase()
        );
    }

    #[test]
    fn torrent_session_trait_is_the_core_entry() {
        let engine = crate::torrent_session();
        let _session: &dyn crate::TorrentSession = &engine;
        assert_eq!(
            std::any::type_name_of_val(&engine),
            std::any::type_name::<crate::BuiltinTorrentEngine>()
        );
        let err = engine
            .download(
                "not-a-torrent",
                std::path::Path::new("nul"),
                std::path::Path::new("nul"),
                &std::collections::HashMap::new(),
                "",
            )
            .unwrap_err();
        assert!(err.contains("unsupported"));
        assert!(
            !err.to_ascii_lowercase().contains("libtorrent"),
            "BT backend must not pretend to be libtorrent: {err}"
        );
    }

    #[test]
    fn torrent_options_keep_v3_limits_without_enabling_seeding() {
        let defaults = TorrentOptions::default();
        assert_eq!(defaults.upload_limit_kib, 1024);
        assert_eq!(defaults.max_connections, 200);
        assert!(defaults.enable_dht);
        let _: BuiltinTorrentEngine = torrent_session();
    }

    #[test]
    fn peer_bitfield_reports_seed_only_when_every_piece_is_available() {
        let mut pieces = vec![false; 10];
        note_peer_availability(5, &[0xff, 0xc0], &mut pieces);
        assert!(pieces.iter().all(|available| *available));

        let mut partial = vec![false; 10];
        note_peer_availability(5, &[0x80, 0x00], &mut partial);
        note_peer_availability(4, &3u32.to_be_bytes(), &mut partial);
        assert!(partial[0]);
        assert!(partial[3]);
        assert!(!partial.iter().all(|available| *available));
    }

    #[test]
    fn piece_selection_sidecar_skips_unselected_file_ranges() {
        let meta = TorrentMeta {
            name: "demo".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: String::new(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 4,
            pieces: vec![[0; 20], [0; 20]],
            length: 8,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "one.bin".into(),
                    size: 4,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "two.bin".into(),
                    size: 4,
                    offset: 4,
                },
            ],
        };
        let path = std::env::temp_dir().join(format!(
            "hls-v7-piece-selection-{}.json",
            std::process::id()
        ));
        fs::write(
            &path,
            serde_json::to_vec(&vec![
                TorrentFileSelection {
                    index: 0,
                    path: "one.bin".into(),
                    selected: false,
                },
                TorrentFileSelection {
                    index: 1,
                    path: "two.bin".into(),
                    selected: true,
                },
            ])
            .unwrap(),
        )
        .unwrap();

        assert!(!piece_is_selected(&meta, 0, &path));
        assert!(piece_is_selected(&meta, 1, &path));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn swarm_cancels_an_inflight_block_when_selection_changes() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        let payload = b"aaaabbbb".to_vec();
        let meta = TorrentMeta {
            name: "cancel-selection".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 4,
            pieces: payload.chunks(4).map(crate::crypto_lite::sha1).collect(),
            length: payload.len() as u64,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "one.bin".into(),
                    size: 4,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "two.bin".into(),
                    size: 4,
                    offset: 4,
                },
            ],
        };
        let root = std::env::temp_dir().join(format!(
            "hls-v7-swarm-cancel-selection-{}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.bin");
        let control = root.join("control");
        let selection = root.join("selection.json");
        fs::write(&control, "run").unwrap();
        let write_selection = |first: bool, second: bool| {
            fs::write(
                &selection,
                serde_json::to_vec(&vec![
                    TorrentFileSelection {
                        index: 0,
                        path: "one.bin".into(),
                        selected: first,
                    },
                    TorrentFileSelection {
                        index: 1,
                        path: "two.bin".into(),
                        selected: second,
                    },
                ])
                .unwrap(),
            )
            .unwrap();
        };
        write_selection(true, false);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (requested_tx, requested_rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let server_payload = payload.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut handshake = [0u8; 68];
            stream.read_exact(&mut handshake).unwrap();
            stream.write_all(&handshake).unwrap();
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            loop {
                let mut header = [0u8; 4];
                if stream.read_exact(&mut header).is_err() {
                    break;
                }
                let mut message = vec![0u8; u32::from_be_bytes(header) as usize];
                if stream.read_exact(&mut message).is_err() || message.is_empty() {
                    break;
                }
                if message[0] != 6 && message[0] != 8 {
                    continue;
                }
                let index = be32(&message[1..5]) as usize;
                let begin = be32(&message[5..9]) as usize;
                let block = be32(&message[9..13]) as usize;
                if message[0] == 8 {
                    cancel_tx.send((index, begin, block)).unwrap();
                    continue;
                }
                if index == 0 {
                    requested_tx.send(()).unwrap();
                    continue;
                }
                let start = index * 4 + begin;
                let mut response = vec![7u8];
                response.extend_from_slice(&(index as u32).to_be_bytes());
                response.extend_from_slice(&(begin as u32).to_be_bytes());
                response.extend_from_slice(&server_payload[start..start + block]);
                stream
                    .write_all(&(response.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(&response).unwrap();
            }
        });

        let selection_for_update = selection.clone();
        let updater = std::thread::spawn(move || {
            requested_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            fs::write(
                selection_for_update,
                serde_json::to_vec(&vec![
                    TorrentFileSelection {
                        index: 0,
                        path: "one.bin".into(),
                        selected: false,
                    },
                    TorrentFileSelection {
                        index: 1,
                        path: "two.bin".into(),
                        selected: true,
                    },
                ])
                .unwrap(),
            )
            .unwrap();
        });

        let mut telemetry = TorrentTelemetry::default();
        download_from_peer_ex_with_telemetry(
            addr,
            &meta,
            &output,
            &control,
            &mut Vec::new(),
            &mut telemetry,
            &mut |_| {},
            &selection,
        )
        .unwrap();
        updater.join().unwrap();
        assert_eq!(
            cancel_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (0, 0, 4)
        );
        let written = fs::read(&output).unwrap();
        assert_eq!(&written[..4], &[0, 0, 0, 0]);
        assert_eq!(&written[4..], b"bbbb");
        server.join().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn swarm_pause_and_cancel_interrupt_inflight_requests_with_distinct_results() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        for (command, expected) in [("pause", "paused"), ("cancel", "canceled")] {
            let root = std::env::temp_dir().join(format!(
                "hls-v7-swarm-control-{}-{command}",
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            let output = root.join("payload.bin");
            let control = root.join("control");
            fs::write(&control, "run").unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = listener.local_addr().unwrap();
            let (requested_tx, requested_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut handshake = [0u8; 68];
                stream.read_exact(&mut handshake).unwrap();
                stream.write_all(&handshake).unwrap();
                stream.write_all(&1u32.to_be_bytes()).unwrap();
                stream.write_all(&[1]).unwrap();
                loop {
                    let mut header = [0u8; 4];
                    stream.read_exact(&mut header).unwrap();
                    let mut message = vec![0; u32::from_be_bytes(header) as usize];
                    stream.read_exact(&mut message).unwrap();
                    match message.first() {
                        Some(&6) => requested_tx.send(()).unwrap(),
                        Some(&8) => {
                            assert_eq!(message.len(), 13);
                            assert_eq!(be32(&message[1..5]), 0);
                            assert_eq!(be32(&message[5..9]), 0);
                            assert_eq!(be32(&message[9..13]), 4);
                            break;
                        }
                        _ => {}
                    }
                }
            });
            let meta = TorrentMeta {
                name: "interrupted".into(),
                magnet: false,
                multi_file: false,
                web_seeds: Vec::new(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                // 显式 Peer 夹具不使用默认公网 tracker。
                announce: vec!["fixture://peer-hint".into()],
                hint_peers: vec![peer.to_string()],
                piece_length: 4,
                pieces: vec![crate::crypto_lite::sha1(b"data")],
                length: 4,
                files: Vec::new(),
            };
            let worker_control = control.clone();
            let worker = std::thread::spawn(move || {
                download_swarm(
                    &meta,
                    &output,
                    &worker_control,
                    &std::collections::HashMap::new(),
                    "",
                    TorrentOptions {
                        enable_dht: false,
                        ..Default::default()
                    },
                    &mut |_| {},
                )
            });
            requested_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            fs::write(&control, command).unwrap();
            assert_eq!(worker.join().unwrap().unwrap_err(), expected);
            server.join().unwrap();
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn aux_torrent_requests_strip_credentials_except_same_origin_web_seeds() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let mut headers = std::collections::HashMap::new();
        headers.insert("Cookie".into(), "session=secret".into());
        headers.insert("Authorization".into(), "Bearer tok".into());
        headers.insert("Proxy-Authorization".into(), "Basic abc".into());
        headers.insert("User-Agent".into(), "HLS-Test".into());

        let same_origin = headers_for_torrent_aux_url(
            "https://private.test:8443/dl/item.torrent",
            "https://private.test:8443/files/payload.bin",
            &headers,
            true,
        );
        assert_eq!(
            same_origin.get("Cookie").map(String::as_str),
            Some("session=secret")
        );
        assert_eq!(
            same_origin.get("Authorization").map(String::as_str),
            Some("Bearer tok")
        );

        let cross_origin = headers_for_torrent_aux_url(
            "https://private.test:8443/dl/item.torrent",
            "https://mirror.other/files/payload.bin",
            &headers,
            true,
        );
        assert!(!cross_origin.contains_key("Cookie"));
        assert!(!cross_origin.contains_key("Authorization"));
        assert!(!cross_origin.contains_key("Proxy-Authorization"));
        assert_eq!(
            cross_origin.get("User-Agent").map(String::as_str),
            Some("HLS-Test")
        );

        let magnet_seed = headers_for_torrent_aux_url(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "https://private.test:8443/files/payload.bin",
            &headers,
            true,
        );
        assert!(!magnet_seed.contains_key("Cookie"));

        // Verify live HTTP tracker announce never transmits Cookie/Authorization on wire.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = tx.send(req);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nd5:peers0:e"
            );
        });
        let meta = TorrentMeta {
            name: "tracker-privacy".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: vec![format!("http://{addr}/announce")],
            hint_peers: Vec::new(),
            piece_length: 4,
            pieces: vec![crate::crypto_lite::sha1(b"data")],
            length: 4,
            files: Vec::new(),
        };
        let _ = announce_peers(&meta, &headers, "", false, None).unwrap();
        let wire = rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .to_ascii_lowercase();
        server.join().unwrap();
        assert!(!wire.contains("cookie:"), "tracker leaked Cookie: {wire}");
        assert!(
            !wire.contains("authorization:"),
            "tracker leaked Authorization: {wire}"
        );
    }

    #[test]
    fn stalled_udp_tracker_interrupts_on_pause_and_cancel() {
        use std::net::UdpSocket;
        use std::sync::mpsc;

        for (command, expected) in [("pause", "paused"), ("cancel", "canceled")] {
            let root = std::env::temp_dir().join(format!(
                "hls-v7-udp-tracker-control-{}-{command}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let control = root.join("control");
            fs::write(&control, "run").unwrap();

            let tracker = UdpSocket::bind("127.0.0.1:0").unwrap();
            tracker
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let addr = tracker.local_addr().unwrap();
            let (received_tx, received_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut buf = [0u8; 64];
                if tracker.recv_from(&mut buf).is_ok() {
                    let _ = received_tx.send(());
                }
            });

            let meta = TorrentMeta {
                name: "stalled-udp".into(),
                magnet: true,
                multi_file: false,
                web_seeds: Vec::new(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                announce: vec![format!("udp://{addr}/announce")],
                hint_peers: Vec::new(),
                piece_length: 0,
                pieces: Vec::new(),
                length: 0,
                files: Vec::new(),
            };
            let worker_control = control.clone();
            let worker = std::thread::spawn(move || {
                announce_peers(
                    &meta,
                    &std::collections::HashMap::new(),
                    "",
                    false,
                    Some(&worker_control),
                )
            });

            received_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let triggered = Instant::now();
            fs::write(&control, command).unwrap();
            let err = worker.join().unwrap().unwrap_err();
            let elapsed = triggered.elapsed();
            server.join().unwrap();

            assert_eq!(err, expected);
            assert!(
                elapsed < Duration::from_secs(2),
                "UDP tracker {command} took too long: {elapsed:?}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn stalled_peer_metadata_interrupts_on_pause_and_cancel() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        for (command, expected) in [("pause", "paused"), ("cancel", "canceled")] {
            let root = std::env::temp_dir().join(format!(
                "hls-v7-peer-meta-control-{}-{command}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let control = root.join("control");
            fs::write(&control, "run").unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = listener.local_addr().unwrap();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut hs = [0u8; 68];
                stream.read_exact(&mut hs).unwrap();
                // Reply with BitTorrent handshake advertising extension support,
                // then stall before sending the extended metadata handshake.
                stream.write_all(&hs).unwrap();
                let _ = ready_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });

            let magnet = TorrentMeta {
                name: "stalled-meta".into(),
                magnet: true,
                multi_file: false,
                web_seeds: Vec::new(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                announce: vec!["fixture://peer-hint".into()],
                hint_peers: vec![peer.to_string()],
                piece_length: 0,
                pieces: Vec::new(),
                length: 0,
                files: Vec::new(),
            };
            let worker_control = control.clone();
            let worker = std::thread::spawn(move || {
                fetch_metadata_from_swarm(
                    &magnet,
                    &std::collections::HashMap::new(),
                    "",
                    false,
                    Some(&worker_control),
                )
            });

            ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let triggered = Instant::now();
            fs::write(&control, command).unwrap();
            let err = worker.join().unwrap().unwrap_err();
            let elapsed = triggered.elapsed();
            let _ = release_tx.send(());
            server.join().unwrap();

            assert_eq!(err, expected);
            assert!(
                elapsed < Duration::from_secs(2),
                "peer metadata {command} took too long: {elapsed:?}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn web_seed_failure_falls_back_to_swarm_peer() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let payload = b"swarm-fallback-ok!".to_vec();
        let piece_hash = crate::crypto_lite::sha1(&payload);

        // 1. Failing HTTP web seed (returns 404 so run_job fails cleanly without retry backoff).
        let web_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let web_addr = web_listener.local_addr().unwrap();
        let web_server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = web_listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        // 2. Local BitTorrent swarm peer serving the verified piece.
        let peer_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let peer_payload = payload.clone();
        let peer_server = std::thread::spawn(move || {
            let (mut stream, _) = peer_listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut hs = [0u8; 68];
            stream.read_exact(&mut hs).unwrap();
            stream.write_all(&hs).unwrap();
            // Send unchoke (id=1).
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            loop {
                let mut header = [0u8; 4];
                if stream.read_exact(&mut header).is_err() {
                    break;
                }
                let len = u32::from_be_bytes(header) as usize;
                let mut msg = vec![0u8; len];
                if stream.read_exact(&mut msg).is_err() || msg.is_empty() {
                    break;
                }
                if msg[0] == 6 && msg.len() >= 13 {
                    let index = be32(&msg[1..5]);
                    let begin = be32(&msg[5..9]) as usize;
                    let block = be32(&msg[9..13]) as usize;
                    let mut resp = vec![7u8];
                    resp.extend_from_slice(&index.to_be_bytes());
                    resp.extend_from_slice(&(begin as u32).to_be_bytes());
                    resp.extend_from_slice(&peer_payload[begin..begin + block]);
                    stream
                        .write_all(&(resp.len() as u32).to_be_bytes())
                        .unwrap();
                    stream.write_all(&resp).unwrap();
                    break;
                }
            }
        });

        // 3. Local HTTP tracker returning compact peer_addr.
        let tracker_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tracker_addr = tracker_listener.local_addr().unwrap();
        let tracker_server = std::thread::spawn(move || {
            let (mut stream, _) = tracker_listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let std::net::SocketAddr::V4(v4) = peer_addr else {
                unreachable!();
            };
            let mut body = b"d5:peers6:".to_vec();
            body.extend_from_slice(&v4.ip().octets());
            body.extend_from_slice(&v4.port().to_be_bytes());
            body.push(b'e');
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        });

        // Build a valid .torrent with both url-list (failing web seed) and announce (tracker).
        let announce = format!("http://{tracker_addr}/announce");
        let web_seed = format!("http://{web_addr}/payload.bin");
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d8:announce");
        torrent.extend_from_slice(format!("{}:{announce}", announce.len()).as_bytes());
        torrent.extend_from_slice(b"4:infod6:lengthi");
        torrent.extend_from_slice(payload.len().to_string().as_bytes());
        torrent.extend_from_slice(b"e4:name11:payload.bin12:piece lengthi");
        torrent.extend_from_slice(payload.len().to_string().as_bytes());
        torrent.extend_from_slice(b"e6:pieces20:");
        torrent.extend_from_slice(&piece_hash);
        torrent.extend_from_slice(b"e8:url-list");
        torrent.extend_from_slice(format!("{}:{web_seed}", web_seed.len()).as_bytes());
        torrent.push(b'e');

        let root =
            std::env::temp_dir().join(format!("hls-v7-webseed-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let torrent_path = root.join("fallback.torrent");
        let output = root.join("payload.bin");
        let control = root.join("control");
        fs::write(&torrent_path, &torrent).unwrap();
        fs::write(&control, "run").unwrap();

        let bytes = download_torrent_with_options(
            torrent_path.to_str().unwrap(),
            &output,
            &control,
            &std::collections::HashMap::new(),
            "",
            TorrentOptions {
                enable_dht: false,
                ..Default::default()
            },
        )
        .unwrap();

        web_server.join().unwrap();
        tracker_server.join().unwrap();
        peer_server.join().unwrap();

        assert_eq!(bytes, payload.len() as u64);
        assert_eq!(fs::read(&output).unwrap(), payload);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_selection_sidecar_fails_closed_instead_of_publishing_zero_bytes() {
        let payload = b"abcdefgh".to_vec();
        let meta = TorrentMeta {
            name: "corrupt-sidecar".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 4,
            pieces: payload.chunks(4).map(crate::crypto_lite::sha1).collect(),
            length: payload.len() as u64,
            files: vec![TorrentFileEntry {
                index: 0,
                path: "corrupt-sidecar".into(),
                size: 8,
                offset: 0,
            }],
        };
        let root =
            std::env::temp_dir().join(format!("hls-v7-corrupt-selection-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.bin");
        let control = root.join("control");
        let bad_selection = root.join("selection.json");
        fs::write(&control, "run").unwrap();
        fs::write(&bad_selection, b"{not-valid-json").unwrap();

        let mut telemetry = TorrentTelemetry::default();
        let err = download_from_peer_ex_with_telemetry(
            "127.0.0.1:1".parse().unwrap(),
            &meta,
            &output,
            &control,
            &mut Vec::new(),
            &mut telemetry,
            &mut |_| {},
            &bad_selection,
        )
        .unwrap_err();
        assert!(err.contains("种子文件选择配置无效"), "{err}");

        // Preallocated all-zero file must ALSO be rejected by verify_selected_pieces even when selection is empty.
        let verify_err = verify_selected_pieces(&output, &meta, &[], &control).unwrap_err();
        assert!(verify_err.contains("Piece 0 需要重新下载"), "{verify_err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_selection_completes_without_peer_connect_when_selected_pieces_already_verified() {
        let payload = b"11112222".to_vec();
        let meta = TorrentMeta {
            name: "partial-ready".into(),
            magnet: false,
            multi_file: true,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: 4,
            pieces: payload.chunks(4).map(crate::crypto_lite::sha1).collect(),
            length: 8,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "a.bin".into(),
                    size: 4,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "b.bin".into(),
                    size: 4,
                    offset: 4,
                },
            ],
        };
        let root =
            std::env::temp_dir().join(format!("hls-v7-partial-ready-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.bin");
        let control = root.join("control");
        let selection = root.join("selection.json");
        fs::write(&control, "run").unwrap();
        // Only piece 1 (bytes 4..8 = "2222") is present on disk; piece 0 is zeros.
        fs::write(&output, b"\x00\x00\x00\x002222").unwrap();
        fs::write(
            &selection,
            serde_json::to_vec(&vec![
                TorrentFileSelection {
                    index: 0,
                    path: "a.bin".into(),
                    selected: false,
                },
                TorrentFileSelection {
                    index: 1,
                    path: "b.bin".into(),
                    selected: true,
                },
            ])
            .unwrap(),
        )
        .unwrap();

        // Unreachable peer address: must return Ok(4) immediately without attempting TCP connect!
        let mut telemetry = TorrentTelemetry::default();
        let selected_bytes = download_from_peer_ex_with_telemetry(
            "127.0.0.1:1".parse().unwrap(),
            &meta,
            &output,
            &control,
            &mut Vec::new(),
            &mut telemetry,
            &mut |_| {},
            &selection,
        )
        .unwrap();
        assert_eq!(selected_bytes, 4);
        let progress_raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(progress_path(&output)).unwrap()).unwrap();
        assert_eq!(progress_raw["downloaded"], 4);
        assert_eq!(progress_raw["total"], 4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bt_proxy_fails_closed_on_invalid_manual_and_routes_peer_tcp_via_http_connect() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // Invalid manual proxy sentinel must fail closed on magnet probe and UDP gate.
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=demo";
        let err = probe_torrent_source(
            magnet,
            &std::collections::HashMap::new(),
            crate::net_policy::INVALID_MANUAL_PROXY,
            false,
        )
        .unwrap_err();
        assert_eq!(err, "手动代理模式未配置代理服务器地址");
        assert!(!udp_allowed_under_proxy("http://127.0.0.1:8080", "1.2.3.4:1337", None).unwrap());

        // Peer TCP download tunnels through HTTP CONNECT proxy instead of direct socket.
        let payload = b"proxied!".to_vec();
        let piece_hash = crate::crypto_lite::sha1(&payload);
        let peer_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let peer_payload = payload.clone();
        let peer_thread = std::thread::spawn(move || {
            let (mut stream, _) = peer_listener.accept().unwrap();
            let mut hs = [0u8; 68];
            stream.read_exact(&mut hs).unwrap();
            stream.write_all(&hs).unwrap();
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap(); // unchoke
            loop {
                let mut hdr = [0u8; 4];
                if stream.read_exact(&mut hdr).is_err() {
                    break;
                }
                let len = u32::from_be_bytes(hdr) as usize;
                let mut msg = vec![0u8; len];
                stream.read_exact(&mut msg).unwrap();
                if msg.first() == Some(&6) {
                    let idx = be32(&msg[1..5]);
                    let begin = be32(&msg[5..9]);
                    let block = be32(&msg[9..13]) as usize;
                    let mut reply = vec![7u8];
                    reply.extend_from_slice(&idx.to_be_bytes());
                    reply.extend_from_slice(&begin.to_be_bytes());
                    reply.extend_from_slice(&peer_payload[..block]);
                    stream
                        .write_all(&(reply.len() as u32).to_be_bytes())
                        .unwrap();
                    stream.write_all(&reply).unwrap();
                    break;
                }
            }
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let tunneled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tunneled_flag = tunneled.clone();
        let proxy_thread = std::thread::spawn(move || {
            let (mut client, _) = proxy_listener.accept().unwrap();
            let mut req = Vec::new();
            let mut byte = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut byte).unwrap();
                req.push(byte[0]);
            }
            let req_str = String::from_utf8_lossy(&req);
            assert!(
                req_str.starts_with(&format!("CONNECT {peer_addr} HTTP/1.1")),
                "unexpected CONNECT request: {req_str}"
            );
            tunneled_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut upstream = std::net::TcpStream::connect(peer_addr).unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
            let mut c2 = client.try_clone().unwrap();
            let mut u2 = upstream.try_clone().unwrap();
            let t1 = std::thread::spawn(move || {
                let _ = std::io::copy(&mut client, &mut upstream);
                let _ = upstream.shutdown(std::net::Shutdown::Write);
            });
            let _ = std::io::copy(&mut u2, &mut c2);
            let _ = c2.shutdown(std::net::Shutdown::Write);
            let _ = t1.join();
        });

        let meta = TorrentMeta {
            name: "proxied.bin".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: vec![peer_addr.to_string()],
            piece_length: payload.len() as u64,
            pieces: vec![piece_hash],
            length: payload.len() as u64,
            files: vec![TorrentFileEntry {
                index: 0,
                path: "proxied.bin".into(),
                size: payload.len() as u64,
                offset: 0,
            }],
        };
        let root = std::env::temp_dir().join(format!("hls-v7-bt-proxy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let output = root.join("proxied.bin");
        let control = root.join("control");
        fs::write(&control, "run").unwrap();

        let bytes = download_swarm(
            &meta,
            &output,
            &control,
            &std::collections::HashMap::new(),
            &format!("http://{proxy_addr}"),
            TorrentOptions {
                enable_dht: false,
                ..Default::default()
            },
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(bytes, payload.len() as u64);
        assert!(tunneled.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fs::read(&output).unwrap(), payload);
        peer_thread.join().unwrap();
        proxy_thread.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fatal_bt_error_short_circuits_selection_and_proxy_config_without_dropping_peer_errors() {
        for fatal in [
            "paused",
            "canceled",
            "手动代理模式未配置代理服务器地址",
            "代理地址无效",
            "原生代理隧道尚不支持 HTTPS 代理协议",
            "不支持的代理协议",
            "代理凭据无效",
            "SOCKS4 代理不支持密码认证",
            "代理端口无效",
            "HTTP 代理认证失败（407）",
            "SOCKS5 代理认证失败",
            "无法读取种子文件选择配置：permission denied",
            "种子文件选择配置无效：expected value",
            "至少选择一个种子文件",
        ] {
            assert!(is_fatal_bt_error(fatal), "expected fatal: {fatal}");
        }
        for transient in [
            "代理连接或握手超时",
            "HTTP 代理拒绝建立 CONNECT 隧道",
            "SOCKS5 代理隧道请求失败（5）",
            "SOCKS4 代理不支持该目标 IP",
            "peer handshake failed",
        ] {
            assert!(
                !is_fatal_bt_error(transient),
                "expected transient per-peer: {transient}"
            );
        }
    }

    #[test]
    fn peer_reader_survives_throttle_sleep_and_delayed_unchoke_without_dropping_seed() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let piece_len = 16 * 1024usize;
        let mut payload = vec![b'A'; piece_len];
        payload.extend_from_slice(&vec![b'B'; piece_len]);
        let pieces: Vec<[u8; 20]> = payload
            .chunks(piece_len)
            .map(crate::crypto_lite::sha1)
            .collect();
        let meta = TorrentMeta {
            name: "throttled-seed.bin".into(),
            magnet: false,
            multi_file: false,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: piece_len as u64,
            pieces,
            length: payload.len() as u64,
            files: vec![TorrentFileEntry {
                index: 0,
                path: "throttled-seed.bin".into(),
                size: payload.len() as u64,
                offset: 0,
            }],
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let server_payload = payload.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut hs = [0u8; 68];
            stream.read_exact(&mut hs).unwrap();
            stream.write_all(&hs).unwrap();
            // Delay initial unchoke past the per-block timeout (250ms) but inside unchoke budget (700ms).
            std::thread::sleep(Duration::from_millis(350));
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            let mut served_pieces = 0usize;
            while served_pieces < 2 {
                let mut hdr = [0u8; 4];
                if stream.read_exact(&mut hdr).is_err() {
                    break;
                }
                let len = u32::from_be_bytes(hdr) as usize;
                if len == 0 {
                    continue;
                }
                let mut msg = vec![0u8; len];
                stream.read_exact(&mut msg).unwrap();
                if msg.first() == Some(&6) && msg.len() >= 13 {
                    let idx = be32(&msg[1..5]) as usize;
                    let begin = be32(&msg[5..9]) as usize;
                    let block = be32(&msg[9..13]) as usize;
                    let offset = idx * piece_len + begin;
                    let mut reply = vec![7u8];
                    reply.extend_from_slice(&(idx as u32).to_be_bytes());
                    reply.extend_from_slice(&(begin as u32).to_be_bytes());
                    reply.extend_from_slice(&server_payload[offset..offset + block]);
                    stream
                        .write_all(&(reply.len() as u32).to_be_bytes())
                        .unwrap();
                    stream.write_all(&reply).unwrap();
                    served_pieces += 1;
                }
            }
        });

        let root =
            std::env::temp_dir().join(format!("hls-v7-bt-throttle-seed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let output = root.join("throttled.bin");
        let control = root.join("control");
        fs::write(&control, "run").unwrap();

        // 16 KiB piece at 16 KiB/s forces net_policy::consume(16 KiB) to sleep ~1000ms on piece 0
        // (or piece 1), exceeding reader_idle (750ms). Suspending reader deadline during throttle
        // keeps the silent seed connected!
        let task_id = format!("bt-g7-3-{}", std::process::id());
        let scope_key = format!("task:{task_id}");
        crate::net_policy::configure_scoped_limit(&scope_key, 16);
        let ctx = crate::net_policy::ThrottleContext {
            task_id,
            task_limit_kib: 16,
            control: control.clone(),
            ..Default::default()
        };
        let result = crate::net_policy::with_throttle_context(Some(ctx), || {
            let mut telemetry = TorrentTelemetry::default();
            download_from_peer_with_timeouts(
                peer_addr,
                &meta,
                &output,
                &control,
                "",
                &mut Vec::new(),
                &mut telemetry,
                &mut |_| {},
                Path::new(""),
                PeerTimeouts {
                    unchoke: Duration::from_millis(700),
                    block: Duration::from_millis(250),
                    reader_idle: Duration::from_millis(750),
                },
            )
        });
        crate::net_policy::clear_scoped_limit(&scope_key);
        server.join().unwrap();

        assert_eq!(result.unwrap(), payload.len() as u64);
        assert_eq!(fs::read(&output).unwrap(), payload);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn swarm_preallocation_marks_payload_sparse_on_windows() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let total_len: u64 = 32 * 1024 * 1024;
        let piece_len: u64 = 1024 * 1024;
        let piece_count = (total_len / piece_len) as usize;
        let tail_bytes = b"tail";
        let mut last_piece = vec![0u8; piece_len as usize];
        let tail_offset_in_piece = piece_len as usize - tail_bytes.len();
        last_piece[tail_offset_in_piece..].copy_from_slice(tail_bytes);

        let mut pieces = vec![[0u8; 20]; piece_count - 1];
        pieces.push(crate::crypto_lite::sha1(&last_piece));

        let meta = TorrentMeta {
            name: "sparse-pack".into(),
            magnet: false,
            multi_file: true,
            web_seeds: Vec::new(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            announce: Vec::new(),
            hint_peers: Vec::new(),
            piece_length: piece_len,
            pieces,
            length: total_len,
            files: vec![
                TorrentFileEntry {
                    index: 0,
                    path: "unselected-big.bin".into(),
                    size: total_len - tail_bytes.len() as u64,
                    offset: 0,
                },
                TorrentFileEntry {
                    index: 1,
                    path: "selected-tail.bin".into(),
                    size: tail_bytes.len() as u64,
                    offset: total_len - tail_bytes.len() as u64,
                },
            ],
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let served_piece = last_piece.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut hs = [0u8; 68];
            stream.read_exact(&mut hs).unwrap();
            stream.write_all(&hs).unwrap();
            stream.write_all(&1u32.to_be_bytes()).unwrap();
            stream.write_all(&[1u8]).unwrap();
            let mut served = 0usize;
            while served < served_piece.len() {
                let mut hdr = [0u8; 4];
                stream.read_exact(&mut hdr).unwrap();
                let len = u32::from_be_bytes(hdr) as usize;
                let mut msg = vec![0u8; len];
                stream.read_exact(&mut msg).unwrap();
                if msg.first() == Some(&6) && msg.len() >= 13 {
                    let idx = be32(&msg[1..5]);
                    let begin = be32(&msg[5..9]) as usize;
                    let block = be32(&msg[9..13]) as usize;
                    let mut reply = vec![7u8];
                    reply.extend_from_slice(&idx.to_be_bytes());
                    reply.extend_from_slice(&(begin as u32).to_be_bytes());
                    reply.extend_from_slice(&served_piece[begin..begin + block]);
                    stream
                        .write_all(&(reply.len() as u32).to_be_bytes())
                        .unwrap();
                    stream.write_all(&reply).unwrap();
                    served += block;
                }
            }
        });

        let root = std::env::temp_dir().join(format!("hls-v7-bt-sparse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let output = root.join("payload.downloading");
        let control = root.join("control");
        let selection = root.join("selection.json");
        fs::write(&control, "run").unwrap();
        fs::write(
            &selection,
            serde_json::to_vec(&vec![
                TorrentFileSelection {
                    index: 0,
                    path: "unselected-big.bin".into(),
                    selected: false,
                },
                TorrentFileSelection {
                    index: 1,
                    path: "selected-tail.bin".into(),
                    selected: true,
                },
            ])
            .unwrap(),
        )
        .unwrap();

        let mut telemetry = TorrentTelemetry::default();
        let bytes = download_from_peer_ex_with_telemetry(
            peer_addr,
            &meta,
            &output,
            &control,
            &mut Vec::new(),
            &mut telemetry,
            &mut |_| {},
            &selection,
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(bytes, piece_len);
        let metadata = fs::metadata(&output).unwrap();
        assert_eq!(metadata.len(), total_len);

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::{
                GetCompressedFileSizeW, FILE_ATTRIBUTE_SPARSE_FILE,
            };
            if (metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE) != 0 {
                let wide: Vec<u16> = output
                    .as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let mut high = 0u32;
                // SAFETY: `wide` is a valid NUL-terminated UTF-16 path without interior NULs,
                // and `high` is a valid writable `u32` out-parameter for `GetCompressedFileSizeW`.
                let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
                let allocated = ((high as u64) << 32) | (low as u64);
                assert!(
                    allocated < 4 * 1024 * 1024,
                    "expected sparse physical allocation << 32 MiB, got {allocated}"
                );
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dht_enforces_proxy_gate_on_every_bootstrap_and_closer_node() {
        use std::net::UdpSocket;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let info_hash = [0x42u8; 20];

        // Manual proxy fails closed without sending any UDP packets; invalid manual proxy errors.
        assert!(dht_get_peers(&info_hash, "http://127.0.0.1:8080", None)
            .unwrap()
            .is_empty());
        assert!(dht_get_peers(&info_hash, crate::net_policy::INVALID_MANUAL_PROXY, None).is_err());

        let boot_allowed = UdpSocket::bind("127.0.0.1:0").unwrap();
        let boot_blocked = UdpSocket::bind("127.0.0.1:0").unwrap();
        let closer_allowed = UdpSocket::bind("127.0.0.1:0").unwrap();
        let closer_blocked = UdpSocket::bind("127.0.0.1:0").unwrap();

        for sock in [
            &boot_allowed,
            &boot_blocked,
            &closer_allowed,
            &closer_blocked,
        ] {
            sock.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
        }

        let boot_allowed_addr = boot_allowed.local_addr().unwrap();
        let boot_blocked_addr = boot_blocked.local_addr().unwrap();
        let closer_allowed_addr = closer_allowed.local_addr().unwrap();
        let closer_blocked_addr = closer_blocked.local_addr().unwrap();

        let blocked_hits = Arc::new(AtomicUsize::new(0));
        let boot_blocked_hits = Arc::clone(&blocked_hits);
        let t_boot_blocked = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            if boot_blocked.recv_from(&mut buf).is_ok() {
                boot_blocked_hits.fetch_add(1, Ordering::SeqCst);
            }
        });
        let closer_blocked_hits = Arc::clone(&blocked_hits);
        let t_closer_blocked = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            if closer_blocked.recv_from(&mut buf).is_ok() {
                closer_blocked_hits.fetch_add(1, Ordering::SeqCst);
            }
        });

        let t_boot_allowed = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (n, src) = boot_allowed.recv_from(&mut buf).unwrap();
            let parsed = bencode::parse(&buf[..n]).unwrap();
            let tx = parsed
                .as_dict()
                .unwrap()
                .get(b"t".as_ref())
                .unwrap()
                .as_bytes()
                .unwrap();
            let mut nodes = Vec::new();
            for addr in [closer_blocked_addr, closer_allowed_addr] {
                let std::net::SocketAddr::V4(v4) = addr else {
                    unreachable!();
                };
                nodes.extend_from_slice(&[0x11u8; 20]);
                nodes.extend_from_slice(&v4.ip().octets());
                nodes.extend_from_slice(&v4.port().to_be_bytes());
            }
            let mut reply = b"d1:rd2:id20:012345678901234567895:nodes".to_vec();
            reply.extend_from_slice(format!("{}:", nodes.len()).as_bytes());
            reply.extend_from_slice(&nodes);
            reply.extend_from_slice(format!("e1:t{}:", tx.len()).as_bytes());
            reply.extend_from_slice(tx);
            reply.extend_from_slice(b"1:y1:re");
            boot_allowed.send_to(&reply, src).unwrap();
        });

        let t_closer_allowed = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (n, src) = closer_allowed.recv_from(&mut buf).unwrap();
            let parsed = bencode::parse(&buf[..n]).unwrap();
            let tx = parsed
                .as_dict()
                .unwrap()
                .get(b"t".as_ref())
                .unwrap()
                .as_bytes()
                .unwrap();
            let compact_peer = [10u8, 20, 30, 40, 0xC8, 0xD5]; // 10.20.30.40:51413
            let mut reply = b"d1:rd2:id20:987654321098765432106:valuesl6:".to_vec();
            reply.extend_from_slice(&compact_peer);
            reply.extend_from_slice(format!("ee1:t{}:", tx.len()).as_bytes());
            reply.extend_from_slice(tx);
            reply.extend_from_slice(b"1:y1:re");
            closer_allowed.send_to(&reply, src).unwrap();
        });

        let boot_allowed_s = boot_allowed_addr.to_string();
        let boot_blocked_s = boot_blocked_addr.to_string();
        let closer_allowed_s = closer_allowed_addr.to_string();
        let closer_blocked_s = closer_blocked_addr.to_string();

        let peers = dht_get_peers_with_gate(
            &info_hash,
            &[&boot_allowed_s, &boot_blocked_s],
            None,
            |target, _| {
                if target == boot_blocked_s || target == closer_blocked_s {
                    Ok(false)
                } else if target == boot_allowed_s || target == closer_allowed_s {
                    Ok(true)
                } else {
                    panic!("unexpected DHT target queried: {target}");
                }
            },
        )
        .unwrap();

        t_boot_allowed.join().unwrap();
        t_closer_allowed.join().unwrap();
        t_boot_blocked.join().unwrap();
        t_closer_blocked.join().unwrap();

        assert_eq!(blocked_hits.load(Ordering::SeqCst), 0);
        assert_eq!(peers, vec!["10.20.30.40:51413".parse().unwrap()]);
    }
}
