//! Task execution adapter for the resident Rust download engine.

use crate::http_engine::extract_http_status;
use crate::net_policy::queue_profile_allowed;
use crate::output_path::{constrain_untrusted_download_dir, logical_canonical, reject_path_escape};
use crate::{
    apply_replay_json_for, run_job_report, with_replay_json, AvScanStatus, CoreCommand, CoreEvent,
    CredentialVault, EventEnvelope, MediaPushRequest, MirrorStatus, PersistentCore, QueueProfile,
    TaskSpec,
};
use base64::{engine::general_purpose::STANDARD, Engine};
pub(crate) use hls_client::request_validation::safe_filename;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

mod paths;
mod settings;

pub use paths::TaskPaths;
use paths::{initialize_torrent_selection, write_torrent_selection};
use settings::validate_queue_profiles;
pub use settings::{CoreSettings, PUBLIC_SETTING_KEYS};

pub(crate) use crate::store::DEFAULT_COOKIE_CREDENTIAL_REF;
const MAX_REPLAY_BODY_BYTES: usize = 128 * 1024;
const HANDOFF_PRESENTER_LEASE_MS: u64 = 15_000;
const ARMED_TASK_REFRESH_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug)]
struct ArmedTaskRefresh {
    task_id: String,
    expires_at: Instant,
}

fn handoff_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

struct TemporaryRequestBody(Option<PathBuf>);

impl Drop for TemporaryRequestBody {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn header_value_allowed(key: &str, value: &str) -> bool {
    !key.is_empty()
        && !key.contains(['\r', '\n', '\0', ':'])
        && !value.chars().any(|ch| ch.is_control())
}

fn reject_task_url(url: &str) -> Result<(), String> {
    let url = url.trim().trim_start_matches('\u{feff}');
    if url.is_empty() {
        return Err("链接为空".into());
    }
    if crate::looks_like_metalink(url) {
        return Ok(());
    }
    if url.chars().any(|ch| ch.is_control()) {
        return Err("链接不能包含控制字符".into());
    }
    if is_importable_local_path(url) {
        return Ok(());
    }
    if crate::http_engine::remote_resource_url_allowed(url) {
        return Ok(());
    }
    Err("链接协议不受支持".into())
}

fn is_pre_expansion_container_source(url: &str) -> bool {
    if crate::looks_like_metalink(url) {
        return true;
    }
    let Some(path) = crate::link_file::local_source_path(url) else {
        return false;
    };
    !path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
}

fn is_torrent_like_source(url: &str) -> bool {
    crate::classify_url(url) == crate::ResourceKind::Torrent
}

fn is_http_source_url(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn resolve_torrent_metadata_proxy(settings: &CoreSettings, url: &str, spec_proxy: &str) -> String {
    let trimmed = spec_proxy.trim();
    if trimmed == crate::net_policy::DIRECT_PROXY_SENTINEL
        || trimmed.eq_ignore_ascii_case("__direct__")
    {
        return crate::net_policy::DIRECT_PROXY_SENTINEL.into();
    }
    if is_http_source_url(url) {
        crate::net_policy::effective_proxy(
            &settings.proxy_mode,
            &settings.proxy_url,
            &settings.proxy_bypass,
            url,
            trimmed,
        )
    } else {
        crate::net_policy::effective_proxy(
            &settings.proxy_mode,
            &settings.proxy_url,
            "",
            url,
            trimmed,
        )
    }
}

static INTERNAL_TEARDOWN_CONTROLS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn internal_teardown_controls() -> &'static Mutex<HashSet<PathBuf>> {
    INTERNAL_TEARDOWN_CONTROLS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn mark_internal_teardown_control(path: &Path) {
    if let Ok(mut set) = internal_teardown_controls().lock() {
        set.insert(path.to_path_buf());
    }
}

fn clear_internal_teardown_control(path: &Path) {
    if let Ok(mut set) = internal_teardown_controls().lock() {
        set.remove(path);
    }
}

fn take_internal_teardown_control(path: &Path) -> bool {
    internal_teardown_controls()
        .lock()
        .ok()
        .is_some_and(|mut set| set.remove(path))
}

fn merge_headers_case_insensitive(
    target: &mut BTreeMap<String, String>,
    overrides: BTreeMap<String, String>,
) {
    for (key, value) in overrides {
        target.retain(|existing, _| !existing.eq_ignore_ascii_case(&key));
        target.insert(key, value);
    }
}

#[derive(Clone, Default)]
struct ExplicitTaskSpecOverrides {
    proxy: String,
    concurrency: u32,
    speed_limit_kib: u32,
    download_dir: String,
    work_dir: String,
    headers: BTreeMap<String, String>,
}

impl ExplicitTaskSpecOverrides {
    fn from_raw(spec: &TaskSpec) -> Self {
        Self {
            proxy: spec.proxy.trim().to_string(),
            concurrency: spec.concurrency,
            speed_limit_kib: spec.speed_limit_kib,
            download_dir: spec.download_dir.trim().to_string(),
            work_dir: spec.work_dir.trim().to_string(),
            headers: spec.headers.clone(),
        }
    }

    fn for_child_headers(&self, from_url: &str, to_url: &str) -> BTreeMap<String, String> {
        let from_origin = crate::credentials::request_origin(from_url);
        let to_origin = crate::credentials::request_origin(to_url);
        let same_origin =
            !from_origin.is_empty() && !to_origin.is_empty() && from_origin == to_origin;
        self.headers
            .iter()
            .filter(|(key, _)| same_origin || !sensitive_header_name(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

pub(crate) use hls_client::request_validation::validate_local_source_path;

fn is_importable_local_path(url: &str) -> bool {
    let bytes = url.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if cfg!(unix) && url.starts_with('/') && !url.starts_with("//") {
        return true;
    }
    if let Some(rest) = url.strip_prefix("\\\\") {
        let server = rest.split(['\\', '/']).next().unwrap_or("");
        return !server.is_empty() && server != "." && server != "?";
    }
    false
}

pub(crate) fn proxy_url_allowed(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return true;
    }
    if url.chars().any(|ch| ch.is_control()) {
        return false;
    }
    url.split_once("://").is_some_and(|(scheme, _)| {
        hls_client::url_credentials::proxy_scheme(&scheme.to_ascii_lowercase())
    })
}

fn validate_helper_executable(path: &str, names: &[&str]) -> Result<(), String> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(());
    }
    reject_path_escape(path)?;
    if path
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '&' | '|' | ';' | '<' | '>'))
    {
        return Err("外部工具路径无效".into());
    }
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if !names
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
    {
        return Err("外部工具路径必须指向 ffmpeg 可执行文件".into());
    }
    Ok(())
}

fn reject_scan_shell(command: &str) -> Result<(), String> {
    crate::av_scan::validate_custom_command(command)
}

pub fn build_job(
    task_id: &str,
    spec: &TaskSpec,
) -> Result<(crate::http_engine::Job, TaskPaths), String> {
    if spec.local_source_path.is_some() {
        return Err("本地文件任务不能构造 HTTP 下载作业".into());
    }
    let paths = TaskPaths::for_task(task_id, spec)?;
    paths.prepare()?;
    let method = crate::http_engine::sanitize_http_method(&spec.request_method);
    let job = crate::http_engine::Job {
        url: spec.url.clone(),
        headers: spec
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        output: paths.output.clone(),
        connections: spec.concurrency.max(1) as usize,
        chunk_bytes: 8 * 1024 * 1024,
        total: spec.expected_size.unwrap_or(0),
        sequential: method.eq_ignore_ascii_case("POST"),
        resume_from: 0,
        proxy: spec.proxy.clone(),
        resource_key: if spec.resource_key.trim().is_empty() {
            crate::http_engine::canonical_url_key(&spec.url)
        } else {
            spec.resource_key.clone()
        },
        etag: spec.etag.clone(),
        last_modified: spec.last_modified.clone(),
        control: paths.control.clone(),
        progress: paths.progress.clone(),
        method,
        body_path: PathBuf::from(&spec.body_path),
        mirrors: spec.mirrors.clone(),
        replay_json: String::new(),
        curl_body_limit: None,
        range_stop: None,
        installer_download: false,
        origin_boundary: spec.origin_boundary.clone(),
    };
    Ok((job, paths))
}

pub(crate) fn hydrate_replay_headers(
    core: &Arc<Mutex<PersistentCore>>,
    mut spec: TaskSpec,
) -> Result<(TaskSpec, String), String> {
    let is_default_cookie = spec.credential_ref.as_deref() == Some(DEFAULT_COOKIE_CREDENTIAL_REF);
    let blob = {
        let locked = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
        spec.proxy = locked.store().hydrate_proxy(&spec.proxy)?;
        let Some(credential_ref) = &spec.credential_ref else {
            return Ok((spec, String::new()));
        };
        locked.store().load_credential(credential_ref)?
    };
    let Some(blob) = blob else {
        if is_default_cookie {
            spec.credential_ref = None;
            return Ok((spec, String::new()));
        }
        return Err("请求凭据不存在，请重新获取站点凭据".to_string());
    };
    if is_default_cookie && blob.trim().is_empty() {
        spec.credential_ref = None;
        return Ok((spec, String::new()));
    }
    let plain = CredentialVault
        .unprotect(&blob)
        .map_err(|_| "请求凭据无法解密，请重新获取站点凭据".to_string())?;
    if is_default_cookie && plain.trim().is_empty() {
        spec.credential_ref = None;
        return Ok((spec, String::new()));
    }
    let context = serde_json::from_str::<serde_json::Map<String, Value>>(&plain)
        .map_err(|_| "请求凭据上下文已损坏，请重新获取站点凭据".to_string())?;
    if is_default_cookie
        && context
            .get("cookie")
            .and_then(Value::as_str)
            .is_none_or(|cookie| cookie.trim().is_empty())
        && context.get("request_headers").is_none()
        && context.get("request_contexts").is_none()
        && context.get("request_body").is_none()
    {
        spec.credential_ref = None;
        return Ok((spec, String::new()));
    }
    match context.get("request_headers") {
        None | Some(Value::Object(_)) => {}
        Some(Value::String(text)) => {
            serde_json::from_str::<serde_json::Map<String, Value>>(text)
                .map_err(|_| "请求凭据中的请求头已损坏，请重新获取站点凭据".to_string())?;
        }
        _ => return Err("请求凭据中的请求头已损坏，请重新获取站点凭据".into()),
    }
    let replay = crate::credentials::bind_replay_source_url(&plain, &spec.url);
    apply_replay_json_for(&mut spec.headers, &replay, &spec.url);
    Ok((spec, replay))
}

pub(crate) fn provisional_task_name(spec: &TaskSpec) -> String {
    if spec.filename.trim().is_empty() && spec.url.starts_with("magnet:?") {
        return crate::torrent_engine::parse_magnet(&spec.url)
            .map(|meta| safe_filename(&meta.name, ""))
            .unwrap_or_else(|_| "torrent".into());
    }
    let name = safe_filename(&spec.filename, &spec.url);
    if spec.resource_kind == crate::ResourceKind::File && !spec.audio_url.trim().is_empty() {
        hls_client::media_ext::normalize_mp4_filename(&name)
    } else {
        name
    }
}

pub(crate) fn validate_filename(filename: &str) -> Result<(), String> {
    if filename.encode_utf16().count() > 255 {
        return Err("文件名超过磁盘允许的长度（最多 255 个 UTF-16 单位），请缩短文件名".into());
    }
    Ok(())
}

struct ScopedSetEntry {
    set: Arc<Mutex<BTreeSet<String>>>,
    key: String,
}

impl Drop for ScopedSetEntry {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.key);
        }
    }
}

#[derive(Clone)]
pub struct CoreCoordinator {
    core: Arc<Mutex<PersistentCore>>,
    active: Arc<Mutex<HashSet<String>>>,
    deleting_tasks: Arc<Mutex<BTreeSet<String>>>,
    in_flight_handoffs: Arc<Mutex<BTreeSet<String>>>,
    retries: Arc<Mutex<HashMap<String, u32>>>,
    update_shutdown: Arc<AtomicBool>,
    settings_cache: Arc<RwLock<Option<settings::CachedSettings>>>,
    settings_version: Arc<AtomicU64>,
    armed_refresh: Arc<Mutex<Option<ArmedTaskRefresh>>>,
    #[cfg(test)]
    worker_wait_started: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

fn sync_configured_ffmpeg(store: &crate::CoreStore) {
    let path = store
        .setting_string("ffmpeg_path", "")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| {
            !value.is_empty()
                && validate_helper_executable(value, &["ffmpeg", "ffmpeg.exe"]).is_ok()
        })
        .map(PathBuf::from);
    crate::media::set_configured_ffmpeg(path);
}

impl CoreCoordinator {
    pub fn new(core: PersistentCore) -> Self {
        sync_configured_ffmpeg(core.store());
        let settings_version = core.store().settings_version();
        Self {
            core: Arc::new(Mutex::new(core)),
            active: Arc::new(Mutex::new(HashSet::new())),
            deleting_tasks: Arc::new(Mutex::new(BTreeSet::new())),
            in_flight_handoffs: Arc::new(Mutex::new(BTreeSet::new())),
            retries: Arc::new(Mutex::new(HashMap::new())),
            update_shutdown: Arc::new(AtomicBool::new(false)),
            settings_cache: Arc::new(RwLock::new(None)),
            settings_version,
            armed_refresh: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            worker_wait_started: Arc::new(Mutex::new(None)),
        }
    }

    fn enter_deleting_task(&self, task_id: &str) -> Result<ScopedSetEntry, String> {
        let mut set = self
            .deleting_tasks
            .lock()
            .map_err(|_| "deleting task registry poisoned".to_string())?;
        set.insert(task_id.to_string());
        Ok(ScopedSetEntry {
            set: Arc::clone(&self.deleting_tasks),
            key: task_id.to_string(),
        })
    }

    fn is_task_deleting(&self, task_id: &str) -> Result<bool, String> {
        Ok(self
            .deleting_tasks
            .lock()
            .map_err(|_| "deleting task registry poisoned".to_string())?
            .contains(task_id))
    }

    fn enter_in_flight_handoff(&self, handoff_id: &str) -> Result<ScopedSetEntry, String> {
        let mut set = self
            .in_flight_handoffs
            .lock()
            .map_err(|_| "in-flight handoff registry poisoned".to_string())?;
        if !set.insert(handoff_id.to_string()) {
            return Err("接管请求正在处理中".into());
        }
        Ok(ScopedSetEntry {
            set: Arc::clone(&self.in_flight_handoffs),
            key: handoff_id.to_string(),
        })
    }

    pub(crate) fn invalidate_settings_cache(&self) {
        if let Ok(mut guard) = self.settings_cache.write() {
            *guard = None;
        }
    }

    pub fn core(&self) -> Arc<Mutex<PersistentCore>> {
        Arc::clone(&self.core)
    }

    pub fn latest_sequence(&self) -> Result<u64, String> {
        self.lock().map(|core| core.latest_sequence())
    }

    pub(crate) fn event_notify(&self) -> Result<Arc<(Mutex<u64>, std::sync::Condvar)>, String> {
        self.lock().map(|core| core.event_notify())
    }

    pub fn events_after(&self, sequence: u64, limit: usize) -> Result<Vec<EventEnvelope>, String> {
        self.lock().map(|core| core.events_after(sequence, limit))
    }

    pub fn store_credential(
        &self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String> {
        self.lock()?
            .store_mut()
            .store_credential(credential_ref, protected_blob, kind)
    }

    pub fn load_credential(&self, credential_ref: &str) -> Result<Option<String>, String> {
        self.lock()?.store().load_credential(credential_ref)
    }

    pub fn delete_credential(&self, credential_ref: &str) -> Result<(), String> {
        self.lock()?.store_mut().delete_credential(credential_ref)
    }

    pub fn default_cookie_configured(&self) -> Result<bool, String> {
        self.lock()?.store().default_cookie_configured()
    }

    pub fn set_default_cookie(&self, cookie: &str) -> Result<(), String> {
        if cookie.len() > 16 * 1024 || cookie.contains(['\r', '\n', '\0']) {
            return Err("默认 Cookie 格式无效或长度超过 16 KiB".into());
        }
        if cookie.trim().is_empty() {
            return self.delete_credential(DEFAULT_COOKIE_CREDENTIAL_REF);
        }
        let replay = serde_json::json!({ "cookie": cookie.trim() }).to_string();
        let protected = CredentialVault.protect(&replay)?;
        self.store_credential(DEFAULT_COOKIE_CREDENTIAL_REF, &protected, "default_cookie")
    }

    pub fn set_site_rule_credential(
        &self,
        host: &str,
        cookie: &str,
        request_headers: &BTreeMap<String, String>,
        clear: bool,
    ) -> Result<(), String> {
        let normalized_host = host.trim().to_ascii_lowercase();
        if normalized_host.is_empty() || normalized_host.len() > 255 {
            return Err("站点规则域名无效".into());
        }
        if cookie.len() > 16 * 1024 || cookie.contains(['\r', '\n', '\0']) {
            return Err("站点 Cookie 格式无效或长度超过 16 KiB".into());
        }
        if request_headers.len() > 64
            || request_headers.iter().any(|(name, value)| {
                name.len() > 128 || value.len() > 16 * 1024 || !header_value_allowed(name, value)
            })
        {
            return Err("站点自定义请求头无效".into());
        }
        // The read, the credential mutation and the pointer write now share one
        // lock guard and one transaction.  Doing them separately is what made
        // this destructive: a `clear` that deleted the credential row first and
        // then failed to persist `site_rules` left a rule pointing at a password
        // that no longer existed anywhere -- the plaintext never reaches the
        // database, so the user has to retype it.  Holding the guard also closes
        // the read-modify-write window in which two concurrent callers could
        // overwrite each other's rules.
        let target_match = crate::site_rules::site_rule_match_host(&normalized_host);
        if target_match.is_empty() {
            return Err("站点规则域名无效".into());
        }
        let mut core = self.lock()?;
        let raw = core.store().setting_string("site_rules", "")?;
        let mut rules = crate::parse_site_rules(&raw);
        let rule_index = rules
            .iter()
            .position(|rule| crate::site_rules::site_rule_match_host(&rule.host) == target_match)
            .ok_or_else(|| "保存凭据前请先保存站点规则".to_string())?;
        // Everything the transaction needs to name is owned by this function, so
        // the borrows handed to `apply_credential_with_settings` cannot outlive
        // the values they point at.
        let (stored_ref, new_ref, protected) = if clear {
            // The stored reference, not a derived one: an imported or hand-edited
            // rule may point at a value `credential_ref_for_host` would never
            // rebuild, so deleting by the derived name would orphan it.
            (
                std::mem::take(&mut rules[rule_index].credential_ref),
                String::new(),
                String::new(),
            )
        } else {
            let replay = serde_json::json!({
                "cookie": cookie.trim(),
                "request_headers": request_headers,
            })
            .to_string();
            let protected = if cfg!(windows) {
                CredentialVault.protect(&replay)?
            } else {
                replay
            };
            let credential_ref = crate::site_rules::credential_ref_for_host(&target_match);
            rules[rule_index].credential_ref = credential_ref.clone();
            (String::new(), credential_ref, protected)
        };
        let write = if clear {
            let trimmed_ref = stored_ref.trim();
            let shared_with_other_rule = rules
                .iter()
                .any(|other| other.credential_ref.trim() == trimmed_ref);
            let shared_with_task_private_ref = !trimmed_ref.starts_with("settings:site-rule:")
                && core.tasks().iter().any(|task| {
                    core.task_spec(&task.task_id)
                        .and_then(|spec| spec.credential_ref.as_deref())
                        .is_some_and(|r| r.trim() == trimmed_ref)
                });
            (!trimmed_ref.is_empty()
                && trimmed_ref != DEFAULT_COOKIE_CREDENTIAL_REF
                && !shared_with_other_rule
                && !shared_with_task_private_ref)
                .then_some(crate::store::CredentialWrite::Delete {
                    credential_ref: trimmed_ref,
                })
        } else {
            Some(crate::store::CredentialWrite::Store {
                credential_ref: &new_ref,
                protected_blob: &protected,
                kind: "site_rule",
            })
        };
        core.store_mut().apply_credential_with_settings(
            write,
            &BTreeMap::from([(
                "site_rules".to_string(),
                serde_json::json!(crate::format_site_rules(&rules)),
            )]),
        )?;
        self.invalidate_settings_cache();
        // `set_setting` used to announce the change; going straight to the store
        // must not silence it, or the UI keeps showing the credential it thought
        // it just saved.
        core.emit(CoreEvent::SettingsChanged {
            keys: vec!["site_rules".to_string()],
        })?;
        Ok(())
    }

    fn offer_eligible_for_armed_refresh(offer: &crate::ResourceOffer) -> bool {
        let url = offer.url.trim();
        offer.local_source_path.is_none()
            && !url.is_empty()
            && crate::http_engine::remote_resource_url_allowed(url)
    }

    fn validate_refresh_offer_urls(
        offer: &crate::ResourceOffer,
        allowed_hosts: &str,
    ) -> Result<(), String> {
        let url = offer.url.trim();
        if !crate::http_engine::remote_resource_url_allowed(url) {
            return Err("下载地址无效或不安全".into());
        }
        if !crate::net_policy::url_allowed(url, allowed_hosts) {
            return Err("地址不在允许的域名白名单中".into());
        }
        let refreshed_audio = offer.audio_url.trim();
        if !refreshed_audio.is_empty() {
            if !crate::http_engine::remote_resource_url_allowed(refreshed_audio)
                || !crate::http_engine::http_fetch_url_allowed(refreshed_audio)
            {
                return Err("音轨下载地址无效或不安全".into());
            }
            if !crate::net_policy::url_allowed(refreshed_audio, allowed_hosts) {
                return Err("音轨下载地址不在允许的域名白名单中".into());
            }
        }
        Ok(())
    }

    pub(crate) fn offer_matches_armed_refresh_task(
        current: &TaskSpec,
        offer: &crate::ResourceOffer,
    ) -> bool {
        if !Self::offer_eligible_for_armed_refresh(offer) {
            return false;
        }
        if current.resource_kind != offer.resource_kind {
            return false;
        }
        let current_dual_track = !current.audio_url.trim().is_empty();
        let offer_dual_track = !offer.audio_url.trim().is_empty();
        if current_dual_track != offer_dual_track {
            return false;
        }

        let current_key = if !current.resource_key.trim().is_empty() {
            current.resource_key.trim().to_string()
        } else {
            crate::http_engine::canonical_url_key(&current.url)
        };
        let offer_key = if !offer.resource_key.trim().is_empty() {
            offer.resource_key.trim().to_string()
        } else {
            crate::http_engine::canonical_url_key(&offer.url)
        };
        if !current_key.is_empty() && current_key == offer_key {
            return true;
        }

        let cur_page_host = refresh_url_host(&current.source_page_url);
        let offer_page_host = refresh_url_host(&offer.source_page_url);
        if let (Some(left), Some(right)) = (cur_page_host.as_deref(), offer_page_host.as_deref()) {
            if !refresh_same_site_or_host(left, right) {
                return false;
            }
        }

        let cur_url_host = refresh_url_host(&current.url);
        let offer_url_host = refresh_url_host(&offer.url);
        let same_url_site = cur_url_host
            .as_deref()
            .zip(offer_url_host.as_deref())
            .is_some_and(|(left, right)| refresh_same_site_or_host(left, right));
        let same_page_site = cur_page_host
            .as_deref()
            .zip(offer_page_host.as_deref())
            .is_some_and(|(left, right)| refresh_same_site_or_host(left, right));
        if !same_url_site && !same_page_site {
            return false;
        }

        let cur_name = current.filename.trim();
        let cur_url_name = refresh_url_basename(&current.url);
        let offer_name = if !offer.filename.trim().is_empty() {
            offer.filename.trim().to_string()
        } else {
            refresh_url_basename(&offer.url)
        };

        let is_stream_or_dual_track = current_dual_track
            || matches!(
                current.resource_kind,
                crate::ResourceKind::Hls | crate::ResourceKind::Dash | crate::ResourceKind::Live
            );

        let cur_ext = refresh_specific_extension(if !cur_name.is_empty() {
            cur_name
        } else {
            &cur_url_name
        });
        let offer_ext = refresh_specific_extension(&offer_name);
        if let (Some(left_ext), Some(right_ext)) = (cur_ext.as_deref(), offer_ext.as_deref()) {
            let compatible = left_ext.eq_ignore_ascii_case(right_ext)
                || (is_stream_or_dual_track
                    && refresh_is_compatible_stream_ext(left_ext)
                    && refresh_is_compatible_stream_ext(right_ext));
            if !compatible {
                return false;
            }
        }

        let name_matches = !offer_name.is_empty()
            && ((!cur_name.is_empty() && offer_name.eq_ignore_ascii_case(cur_name))
                || (!cur_url_name.is_empty() && offer_name.eq_ignore_ascii_case(&cur_url_name)));
        if name_matches {
            if refresh_is_generic_filename(&offer_name) {
                let exact_url_host = cur_url_host.is_some() && cur_url_host == offer_url_host;
                return same_page_site || (cur_page_host.is_none() && exact_url_host);
            }
            return true;
        }

        let cur_page_key = crate::http_engine::canonical_url_key(&current.source_page_url);
        let offer_page_key = crate::http_engine::canonical_url_key(&offer.source_page_url);
        let same_exact_page = crate::http_engine::http_fetch_url_allowed(&current.source_page_url)
            && !cur_page_key.is_empty()
            && cur_page_key == offer_page_key;

        if is_stream_or_dual_track {
            let height_compatible = current.preferred_height == 0
                || offer.preferred_height == 0
                || current.preferred_height == offer.preferred_height;
            if same_exact_page && height_compatible {
                return true;
            }
        } else if current.resource_kind == crate::ResourceKind::File
            && offer.filename.trim().is_empty()
            && same_exact_page
        {
            return true;
        }

        false
    }

    fn build_refreshed_spec(current: &TaskSpec, offer: &crate::ResourceOffer) -> TaskSpec {
        let mut spec = current.clone();
        if spec.resource_key.trim().is_empty() && spec.local_source_path.is_none() {
            spec.resource_key = crate::http_engine::canonical_url_key(&current.url);
        }
        let new_url = offer.url.trim().to_string();
        drop_cross_origin_task_secrets(&mut spec, &current.url, &new_url);
        spec.url = new_url;
        if !offer.audio_url.trim().is_empty() {
            spec.audio_url = offer.audio_url.trim().to_string();
            spec.expected_size = None;
        }
        spec.credential_ref = offer.credential_ref.clone();
        spec.replay_context_ref = offer.replay_context_ref.clone();
        if !offer.source_page_url.trim().is_empty() {
            spec.source_page_url = offer.source_page_url.trim().to_string();
        }
        if !offer.request_method.trim().is_empty() {
            spec.request_method = crate::http_engine::sanitize_http_method(&offer.request_method);
        }
        spec
    }

    fn arm_task_refresh(&self, task_id: &str) -> Result<Vec<EventEnvelope>, String> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            if let Ok(mut guard) = self.armed_refresh.lock() {
                *guard = None;
            }
            return Ok(Vec::new());
        }
        let mut core = self.lock()?;
        if core.task_spec(task_id).is_none() || core.snapshot(task_id).is_none() {
            return Err(format!("unknown task {task_id}"));
        }
        if let Ok(mut guard) = self.armed_refresh.lock() {
            *guard = Some(ArmedTaskRefresh {
                task_id: task_id.to_string(),
                expires_at: Instant::now() + ARMED_TASK_REFRESH_TTL,
            });
        }
        core.emit(CoreEvent::Toast {
            level: "info".into(),
            message: "已进入刷新地址模式：请在浏览器重新点击该下载链接".into(),
        })
    }

    fn clear_armed_refresh_for_task(&self, task_id: &str) {
        if let Ok(mut guard) = self.armed_refresh.lock() {
            if guard.as_ref().is_some_and(|armed| armed.task_id == task_id) {
                *guard = None;
            }
        }
    }

    #[cfg(test)]
    fn expire_armed_refresh_for_test(&self) {
        if let Ok(mut guard) = self.armed_refresh.lock() {
            if let Some(armed) = guard.as_mut() {
                armed.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
    }

    fn auto_resume_refreshed_task(&self, task_id: &str) -> Result<Vec<EventEnvelope>, String> {
        let mut events = Vec::new();
        if let Ok(mut map) = self.retries.lock() {
            map.remove(task_id);
        }
        if self.worker_is_active(task_id)? {
            events.extend(self.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: "pause".into(),
            })?);
            self.wait_for_worker_stop(task_id)?;
        }
        let next_action = self.lock()?.snapshot(task_id).cloned().and_then(|task| {
            ["resume", "retry", "start"]
                .into_iter()
                .find(|candidate| task.available_actions.iter().any(|item| item == candidate))
        });
        if let Some(action) = next_action {
            events.extend(self.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: action.into(),
            })?);
        }
        Ok(events)
    }

    fn try_consume_armed_refresh_offer(
        &self,
        offer: &crate::ResourceOffer,
    ) -> Result<Option<Vec<EventEnvelope>>, String> {
        if !Self::offer_eligible_for_armed_refresh(offer) {
            return Ok(None);
        }
        let committed = {
            let mut core = self.lock()?;
            let armed_task_id = {
                let mut guard = self
                    .armed_refresh
                    .lock()
                    .map_err(|_| "armed refresh mutex poisoned".to_string())?;
                match guard.as_ref() {
                    Some(armed) if Instant::now() < armed.expires_at => {
                        let task_id = armed.task_id.clone();
                        if core.task_spec(&task_id).is_none() || core.snapshot(&task_id).is_none() {
                            *guard = None;
                            None
                        } else {
                            Some(task_id)
                        }
                    }
                    Some(_) => {
                        *guard = None;
                        None
                    }
                    None => None,
                }
            };
            let Some(armed_task_id) = armed_task_id else {
                return Ok(None);
            };
            let current = core
                .task_spec(&armed_task_id)
                .cloned()
                .ok_or_else(|| format!("unknown task {armed_task_id}"))?;
            if !Self::offer_matches_armed_refresh_task(&current, offer) {
                return Ok(None);
            }
            let allowed_hosts = core.store().setting_string("allowed_hosts", "")?;
            Self::validate_refresh_offer_urls(offer, &allowed_hosts)?;
            let spec = Self::build_refreshed_spec(&current, offer);
            let events =
                core.apply_armed_refresh(&armed_task_id, spec, offer.handoff_id.clone(), None)?;
            if let Ok(mut guard) = self.armed_refresh.lock() {
                if guard
                    .as_ref()
                    .is_some_and(|armed| armed.task_id == armed_task_id)
                {
                    *guard = None;
                }
            }
            (armed_task_id, events)
        };
        let (armed_task_id, mut events) = committed;
        if let Ok(resumed) = self.auto_resume_refreshed_task(&armed_task_id) {
            events.extend(resumed);
        }
        Ok(Some(events))
    }

    fn prepare_quick_handoff_spec(
        &self,
        offer: &crate::ResourceOffer,
    ) -> Result<Option<(TaskSpec, String)>, String> {
        let settings = self.settings()?;
        if !settings.quick_download_enabled
            || self.require_legal().is_err()
            || !PersistentCore::offer_eligible_for_quick_accept(offer)
        {
            return Ok(None);
        }
        let filename = if !offer.filename.trim().is_empty() {
            offer.filename.clone()
        } else {
            offer
                .url
                .split(['?', '#'])
                .next()
                .unwrap_or(&offer.url)
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or("download")
                .to_string()
        };
        let (base_spec, base_explicit_proxy) = match self
            .apply_defaults_to_spec_with_explicit_proxy(
                TaskSpec {
                    url: offer.url.clone(),
                    resource_kind: offer.resource_kind,
                    local_source_path: offer.local_source_path.clone(),
                    title: if offer.title.trim().is_empty() {
                        filename.clone()
                    } else {
                        offer.title.clone()
                    },
                    filename,
                    queue_id: crate::DEFAULT_QUEUE_ID.into(),
                    request_method: offer.request_method.clone(),
                    mime_type: offer.mime_type.clone(),
                    credential_ref: offer.credential_ref.clone(),
                    replay_context_ref: offer.replay_context_ref.clone(),
                    expected_size: (offer.audio_url.trim().is_empty() && offer.size > 0)
                        .then_some(offer.size),
                    preferred_bandwidth: offer.preferred_bandwidth,
                    preferred_height: offer.preferred_height,
                    preferred_variant_id: offer.preferred_variant_id.clone(),
                    source_page_url: offer.source_page_url.clone(),
                    audio_url: offer.audio_url.clone(),
                    resource_key: offer.resource_key.clone(),
                    ..Default::default()
                },
                false,
            ) {
            Ok(pair) => pair,
            Err(_) => return Ok(None),
        };
        let (expanded, explicit_proxy, _) = match self.expand_create_with_explicit_and_proxy(
            base_spec,
            &ExplicitTaskSpecOverrides::default(),
            &base_explicit_proxy,
            false,
        ) {
            Ok(mut list) if list.len() == 1 => match list.pop() {
                Some(triple) => triple,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        let sealed = match seal_spec_secrets(self, expanded) {
            Ok(spec) => spec,
            Err(_) => return Ok(None),
        };
        Ok(Some((sealed, explicit_proxy)))
    }

    pub(crate) fn admit_handoff(&self, handoff_json: &str) -> Result<String, String> {
        let mut original: crate::contract::BrowserHandoff = serde_json::from_str(handoff_json)
            .map_err(|error| format!("decode browser handoff: {error}"))?;
        let mut handoff = crate::url_credentials::redact_urls(original.clone())?;
        if handoff.id.trim().is_empty()
            || handoff.offer.handoff_id != handoff.id
            || handoff.status != "pending"
            || handoff.presentation != "queued"
            || handoff.task_id.is_some()
        {
            return Err("浏览器交接初始状态无效".into());
        }
        let has_armed = self
            .armed_refresh
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some());
        if !has_armed {
            let quick_policy = match self.prepare_quick_handoff_spec(&original.offer)? {
                Some((spec, ep)) => {
                    crate::core_service::QuickHandoffPolicy::Prepared(Box::new(spec), ep)
                }
                None => crate::core_service::QuickHandoffPolicy::Disabled,
            };
            let (encoded, quick_task_id) = self
                .lock()?
                .admit_handoff_with_quick_spec(handoff_json, quick_policy)?;
            if quick_task_id.is_some() {
                let _ = self.start_next_queued(false);
            }
            return Ok(encoded);
        }
        let (armed_task_id, encoded) = {
            let mut core = self.lock()?;
            if !handoff.request_id.is_empty() {
                if let Some(existing) = core
                    .store()
                    .query_handoffs(None, Some(&handoff.request_id), false)?
                    .pop()
                {
                    return Ok(existing);
                }
            }
            if !core
                .store()
                .query_handoffs(Some(&handoff.id), None, false)?
                .is_empty()
            {
                return Err("交接编号已属于另一请求".into());
            }
            let armed_task_id = if Self::offer_eligible_for_armed_refresh(&original.offer) {
                let mut guard = self
                    .armed_refresh
                    .lock()
                    .map_err(|_| "armed refresh mutex poisoned".to_string())?;
                match guard.as_ref() {
                    Some(armed) if Instant::now() < armed.expires_at => {
                        let task_id = armed.task_id.clone();
                        match (core.task_spec(&task_id), core.snapshot(&task_id)) {
                            (Some(current), Some(_)) => {
                                Self::offer_matches_armed_refresh_task(current, &original.offer)
                                    .then_some((task_id, current.clone()))
                            }
                            _ => {
                                *guard = None;
                                None
                            }
                        }
                    }
                    Some(_) => {
                        *guard = None;
                        None
                    }
                    None => None,
                }
            } else {
                None
            };
            let Some((armed_task_id, current)) = armed_task_id else {
                drop(core);
                let quick_policy = match self.prepare_quick_handoff_spec(&original.offer)? {
                    Some((spec, ep)) => {
                        crate::core_service::QuickHandoffPolicy::Prepared(Box::new(spec), ep)
                    }
                    None => crate::core_service::QuickHandoffPolicy::Disabled,
                };
                let (encoded, quick_task_id) = self
                    .lock()?
                    .admit_handoff_with_quick_spec(handoff_json, quick_policy)?;
                if quick_task_id.is_some() {
                    let _ = self.start_next_queued(false);
                }
                return Ok(encoded);
            };
            let allowed_hosts = core.store().setting_string("allowed_hosts", "")?;
            Self::validate_refresh_offer_urls(&original.offer, &allowed_hosts)?;
            let spec = Self::build_refreshed_spec(&current, &original.offer);
            original.status = "accepted".into();
            original.task_id = Some(armed_task_id.clone());
            handoff.status = "accepted".into();
            handoff.task_id = Some(armed_task_id.clone());
            let encoded = serde_json::to_string(&handoff)
                .map_err(|error| format!("encode browser handoff: {error}"))?;
            core.apply_armed_refresh(&armed_task_id, spec, handoff.id.clone(), Some(original))?;
            if let Ok(mut guard) = self.armed_refresh.lock() {
                if guard
                    .as_ref()
                    .is_some_and(|armed| armed.task_id == armed_task_id)
                {
                    *guard = None;
                }
            }
            (armed_task_id, encoded)
        };
        if let Err(error) = self.auto_resume_refreshed_task(&armed_task_id) {
            crate::record_runtime_log(
                "armed_refresh_resume_failed",
                serde_json::json!({"task_id": armed_task_id, "error": error}),
            );
        }
        Ok(encoded)
    }

    pub fn save_handoff(
        &self,
        handoff_id: &str,
        handoff_json: &str,
        status: &str,
        task_id: Option<&str>,
        created_at_ms: u64,
    ) -> Result<(), String> {
        self.lock()?.store_mut().save_handoff(
            handoff_id,
            handoff_json,
            status,
            task_id,
            created_at_ms,
        )
    }

    pub(crate) fn player_thumbnail(
        &self,
        task_id: &str,
        seconds: Option<f64>,
    ) -> Result<String, String> {
        {
            let state = player_ui_state().lock().map_err(|_| "player state lock")?;
            if !state.active || state.task_id != task_id {
                return Err("播放会话已改变".into());
            }
        }
        let Some(seconds) = seconds else {
            crate::player_thumbnail::cancel();
            return Ok(String::new());
        };
        let player = shared_player()?;
        let metadata = player.metadata();
        if metadata.session_active != Some(true) || seconds > metadata.duration_seconds {
            return Err("当前位置尚未就绪".into());
        }
        let image = crate::player_thumbnail::decode(&player.source_url()?, seconds)?;
        let state = player_ui_state().lock().map_err(|_| "player state lock")?;
        if !state.active || state.task_id != task_id {
            return Err("播放会话已改变".into());
        }
        Ok(image)
    }

    pub fn load_handoffs(&self) -> Result<Vec<String>, String> {
        self.lock()?.store().load_handoffs()
    }

    pub fn query_handoffs(
        &self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String> {
        self.lock()?
            .store()
            .query_handoffs(handoff_id, client_request_id, pending_only)
    }

    pub fn query_handoffs_page(
        &self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
        after: Option<[i64; 2]>,
    ) -> Result<(Vec<String>, Option<[i64; 2]>), String> {
        self.lock()?
            .store()
            .query_handoffs_page(handoff_id, client_request_id, pending_only, after)
    }

    fn request_media_push(&self, request: MediaPushRequest) -> Result<Vec<EventEnvelope>, String> {
        if request.id.trim().is_empty() || request.id.len() > 160 {
            return Err("媒体推送请求编号无效".into());
        }
        if !matches!(request.push_kind.as_str(), "cast" | "tvbox") {
            return Err("媒体推送类型无效".into());
        }
        if request.status != "pending" {
            return Err("媒体推送请求状态无效".into());
        }
        let lower = request.url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || request.url.chars().any(char::is_control)
        {
            return Err("媒体推送地址无效".into());
        }
        self.lock()?
            .handle(CoreCommand::RequestMediaPush { request })
    }

    fn resolve_media_push(
        &self,
        request_id: &str,
        status: &str,
        message: &str,
        location: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        if !matches!(status, "done" | "failed" | "canceled") {
            return Err("媒体推送结果状态无效".into());
        }
        self.lock()?.handle(CoreCommand::ResolveMediaPush {
            request_id: request_id.to_string(),
            status: status.to_string(),
            message: message.trim().chars().take(300).collect(),
            location: location.trim().chars().take(2048).collect(),
        })
    }

    pub(crate) fn lock(&self) -> Result<std::sync::MutexGuard<'_, PersistentCore>, String> {
        self.core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())
    }

    pub(crate) fn raw_tasks(&self) -> Result<Vec<crate::TaskSnapshot>, String> {
        Ok(self.lock()?.tasks())
    }

    pub(crate) fn scheduler_task_flags(&self) -> Result<(bool, bool), String> {
        Ok(self.lock()?.scheduler_task_flags())
    }

    pub fn transfer_summary(&self) -> Result<(usize, u64), String> {
        Ok(self.lock()?.transfer_summary())
    }

    pub fn tasks(&self) -> Result<Vec<crate::TaskSnapshot>, String> {
        self.refresh_output_flags()?;
        let (mut tasks, specs) = {
            let core = self.lock()?;
            let tasks = core.tasks();
            let specs: HashMap<_, _> = tasks
                .iter()
                .filter_map(|task| {
                    core.task_spec(&task.task_id)
                        .cloned()
                        .map(|spec| (task.task_id.clone(), spec))
                })
                .collect();
            (tasks, specs)
        };
        enrich_task_snapshots(&mut tasks, &specs);
        Ok(tasks)
    }

    pub(crate) fn task_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<hls_protocol::TaskPage, String> {
        let (mut page, specs) = {
            let core = self.lock()?;
            let page = core.task_page(after, limit)?;
            let specs: HashMap<_, _> = page
                .tasks
                .iter()
                .filter_map(|task| {
                    core.task_spec(&task.task_id)
                        .cloned()
                        .map(|spec| (task.task_id.clone(), spec))
                })
                .collect();
            (page, specs)
        };
        // Resolve published files and preview checkpoints outside the Core lock,
        // for this page only. The new IPC path must preserve snapshot semantics.
        enrich_task_snapshots(&mut page.tasks, &specs);
        let mut bytes = 0;
        for (index, task) in page.tasks.iter().enumerate() {
            bytes += serde_json::to_vec(task)
                .map_err(|error| error.to_string())?
                .len()
                + 1;
            if bytes > hls_protocol::V7_PAGE_PAYLOAD_BUDGET {
                if index == 0 {
                    return Err("单个任务超过 IPC 分页大小限制".into());
                }
                page.tasks.truncate(index);
                page.next = page.tasks.last().map(|task| task.task_id.clone());
                break;
            }
        }
        Ok(page)
    }

    fn refresh_output_flags(&self) -> Result<(), String> {
        let completed: Vec<_> = {
            let core = self.lock()?;
            core.tasks()
                .into_iter()
                .filter(|task| matches!(task.status.as_str(), "completed" | "done"))
                .filter_map(|task| {
                    core.task_spec(&task.task_id)
                        .cloned()
                        .map(|spec| (task, spec))
                })
                .collect()
        };
        for (task, spec) in completed {
            let Ok(paths) = TaskPaths::for_task(&task.task_id, &spec) else {
                continue;
            };
            // Published-path reads and filesystem metadata may block, e.g. on
            // a disconnected volume. Never perform them under the Core lock.
            let missing = !resolved_snapshot_output(Some(&task), &paths).exists();
            let mut core = self.lock()?;
            let unchanged = core.snapshot(&task.task_id).is_some_and(|current| {
                matches!(current.status.as_str(), "completed" | "done")
                    && current.output_path == task.output_path
            }) && core.task_spec(&task.task_id) == Some(&spec);
            if unchanged {
                core.mark_output_missing(&task.task_id, missing)?;
            }
        }
        Ok(())
    }

    fn save_site_profile(&self, task_id: &str) -> Result<Vec<EventEnvelope>, String> {
        let spec = self
            .lock()?
            .task_spec(task_id)
            .cloned()
            .ok_or_else(|| format!("unknown task {task_id}"))?;
        let host = crate::site_rules::host_of(&spec.url);
        if host.is_empty() || !crate::site_rules::valid_site_rule_host(&host) {
            return Err("当前任务链接不支持保存站点规则".into());
        }
        let (proxy_mode, proxy) = match spec.proxy.trim() {
            crate::net_policy::DIRECT_PROXY_SENTINEL => ("direct".to_string(), String::new()),
            crate::net_policy::SYSTEM_PROXY_SENTINEL => ("system".to_string(), String::new()),
            "" | crate::net_policy::INVALID_MANUAL_PROXY => (String::new(), String::new()),
            other if proxy_url_allowed(other) => ("manual".to_string(), other.to_string()),
            _ => (String::new(), String::new()),
        };
        let origin = spec
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("origin"))
            .and_then(|(_, value)| {
                let trimmed = value.trim();
                let lower = trimmed.to_ascii_lowercase();
                if lower.starts_with("http://") {
                    Some(format!("http://{}", &trimmed[7..]))
                } else if lower.starts_with("https://") {
                    Some(format!("https://{}", &trimmed[8..]))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let match_host = crate::site_rules::site_rule_match_host(&host);
        let mut minted_credential: Option<(String, String)> = None;
        let credential_ref = match spec.credential_ref.as_deref().map(str::trim) {
            None | Some("") | Some(DEFAULT_COOKIE_CREDENTIAL_REF) => String::new(),
            Some(existing_ref) => {
                if let Some(blob) = self.load_credential(existing_ref)? {
                    let site_ref = crate::site_rules::credential_ref_for_host(&match_host);
                    minted_credential = Some((site_ref.clone(), blob));
                    site_ref
                } else {
                    String::new()
                }
            }
        };
        let raw = self.lock()?.store().setting_string("site_rules", "")?;
        let mut rules = crate::parse_site_rules(&raw);
        crate::upsert_site_rule(
            &mut rules,
            crate::SiteRule {
                host: host.clone(),
                speed_limit_kib: spec.speed_limit_kib,
                concurrency: spec.concurrency,
                proxy,
                proxy_mode,
                referer: spec
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("referer"))
                    .map(|(_, value)| value.clone())
                    .unwrap_or_default(),
                origin,
                user_agent: spec
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
                    .map(|(_, value)| value.clone())
                    .unwrap_or_default(),
                credential_ref,
                ..Default::default()
            },
        );
        let encoded = crate::format_site_rules(&rules);
        crate::site_rules::validate_site_rules(&encoded)?;
        if let Some((site_ref, blob)) = minted_credential {
            self.store_credential(&site_ref, &blob, "site_rule")?;
        }
        self.set_setting("site_rules", serde_json::json!(encoded))?;
        self.lock()?.emit(CoreEvent::Toast {
            level: "site_profile".into(),
            message: format!("已保存 {host} 的站点规则"),
        })
    }

    pub(crate) fn resolved_url_proxy(&self, target_url: &str) -> Result<(String, String), String> {
        let settings = self.settings()?;
        let proxy = self.transfer_proxy(&settings_proxy(&settings, target_url))?;
        Ok((proxy, settings.proxy_bypass))
    }

    pub fn player_embed(&self, embed: crate::PlayerEmbed) -> Result<Vec<EventEnvelope>, String> {
        // Serialize with play/stop so old geometry can never reach a replacement
        // libmpv session. No Core/database lock is held across the player IPC.
        let mut state = player_ui_state()
            .lock()
            .map_err(|_| "player session lock")?;
        if !state.active || state.session_generation != embed.session_generation {
            return Err("播放会话已改变，请刷新播放器状态".into());
        }
        if embed.layout_generation <= state.layout_generation {
            return Err("播放器布局请求已过期".into());
        }
        if let Some(parent) = embed.parent_hwnd {
            if parent <= 1
                || embed.x < 0
                || embed.y < 0
                || !(1..=16384).contains(&embed.width)
                || !(1..=16384).contains(&embed.height)
            {
                return Err("播放器宿主区域无效".into());
            }
            shared_player()?.attach_embed_hwnd(
                parent,
                embed.x,
                embed.y,
                embed.width,
                embed.height,
            )?;
        } else {
            shared_player()?.detach_embed()?;
        }
        state.layout_generation = embed.layout_generation;
        emit_player_session(self, &state)
    }

    pub fn player_control(
        &self,
        generation: u64,
        action: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        player_control_events(self, action, Some(generation))
    }

    pub(crate) fn validate_subtitle_player(&self, generation: u64) -> Result<(), String> {
        let state = player_ui_state()
            .lock()
            .map_err(|_| "player session lock")?;
        if generation == 0 || !state.active || state.session_generation != generation {
            return Err("播放会话已改变，请重新开启字幕翻译".into());
        }
        Ok(())
    }

    pub(crate) fn player_subtitle_audio(
        &self,
        generation: u64,
        position: f64,
        seconds: f64,
        cancelled: impl Fn() -> bool,
    ) -> Result<serde_json::Value, String> {
        let server = shared_local_media()?;
        // Decode only bytes already owned by Core. Never hand origin credentials
        // to FFmpeg or reissue the browser's original request for subtitles.
        let url = {
            let state = player_ui_state()
                .lock()
                .map_err(|_| "player session lock")?;
            if generation == 0 || !state.active || state.session_generation != generation {
                return Err("播放会话已改变，请重新开启字幕翻译".into());
            }
            mount_task_url(self, &state.task_id, server)?
        };
        let token = media_token_from_url(&url).ok_or("字幕音轨缺少媒体标识")?;
        let metadata = shared_player()?.metadata();
        let audio_index = metadata
            .tracks
            .iter()
            .filter(|track| track.kind == "audio")
            .position(|track| track.selected)
            .unwrap_or(0);
        let result = crate::subtitle_audio_source::decode(
            &serde_json::json!({"url": url, "audio_index": audio_index}),
            position,
            seconds,
            || cancelled() || self.validate_subtitle_player(generation).is_err(),
        );
        server.unmount(&token);
        self.validate_subtitle_player(generation)?;
        result
    }

    pub fn cast_control(
        &self,
        generation: u64,
        action: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        cast_control_events(self, action, Some(generation))
    }

    pub fn dispatch(&self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String> {
        if matches!(&command, CoreCommand::Shutdown) {
            // A process exit is also an update boundary: stop workers and wait
            // for their latest resume/checkpoint state before closing IPC.
            self.prepare_for_update(Duration::from_secs(8))?;
            return self.dispatch_inner(command);
        }
        if let CoreCommand::ClearCompleted = command {
            let ids: Vec<_> = self
                .lock()?
                .tasks()
                .into_iter()
                .filter(|task| matches!(task.status.as_str(), "completed" | "done"))
                .map(|task| task.task_id)
                .collect();
            let mut events = Vec::new();
            for task_id in ids {
                events.extend(self.dispatch_inner(CoreCommand::TaskAction {
                    task_id,
                    action: "delete".into(),
                })?);
            }
            let _ = self
                .lock()
                .and_then(|mut core| core.store_mut().gc_orphan_credentials(60_000));
            return Ok(events);
        }
        if let CoreCommand::SaveSiteProfile { task_id } = command {
            return self.save_site_profile(&task_id);
        }
        if let CoreCommand::ImportPaths { paths } = command {
            let mut events = Vec::new();
            let mut failures = Vec::new();
            for (index, path) in paths.into_iter().enumerate() {
                match self.dispatch(CoreCommand::CreateTask {
                    spec: TaskSpec {
                        url: path,
                        ..Default::default()
                    },
                }) {
                    Ok(imported) => {
                        for event in imported {
                            if let CoreEvent::Error { message, .. } = &event.event {
                                failures.push(format!("第 {} 项：{message}", index + 1));
                            } else {
                                events.push(event);
                            }
                        }
                    }
                    Err(error) => failures.push(format!("第 {} 项：{error}", index + 1)),
                }
            }
            if !failures.is_empty() {
                let count = events
                    .iter()
                    .filter(|event| matches!(event.event, CoreEvent::TaskCreated { .. }))
                    .count();
                events.extend(self.lock()?.emit(CoreEvent::Error {
                    code: "import_partial_failure".into(),
                    message: format!(
                        "已导入 {count} 项任务，{} 项导入失败：\n{}",
                        failures.len(),
                        failures.join("\n")
                    ),
                })?);
            }
            return Ok(events);
        }
        if let CoreCommand::ImportCurl { command, options } = command {
            return self.import_curl_command(&command, options);
        }
        if let CoreCommand::ExportTasks { task_ids, format } = command {
            let (tasks, media) = {
                let core = self.lock()?;
                let tasks = core.tasks();
                let media = tasks
                    .iter()
                    .filter_map(|task| {
                        let spec = core.task_spec(&task.task_id)?;
                        Some((
                            task.task_id.clone(),
                            (spec.audio_url.clone(), spec.torrent_selection.clone()),
                        ))
                    })
                    .collect();
                (tasks, media)
            };
            let (format, data, task_count) =
                crate::task_export::export_tasks_with_media(&tasks, &task_ids, &format, media)?;
            return self.lock()?.emit(CoreEvent::TaskExport {
                format,
                data,
                task_count,
            });
        }
        if let CoreCommand::HarvestPage {
            url,
            referer,
            probe_urls,
        } = command
        {
            return harvest_page(self, &url, &referer, &probe_urls);
        }
        if let CoreCommand::RefreshTaskRequest {
            task_id,
            url,
            cookie,
            auto_resume,
        } = command
        {
            return refresh_task_request(self, &task_id, &url, &cookie, auto_resume);
        }
        if let CoreCommand::ArmTaskRefresh { task_id } = command {
            return self.arm_task_refresh(&task_id);
        }
        if let CoreCommand::OfferResource { offer } = command {
            if let Some(events) = self.try_consume_armed_refresh_offer(&offer)? {
                return Ok(events);
            }
            return self.dispatch_inner(CoreCommand::OfferResource { offer });
        }
        if let CoreCommand::ProbeTorrent { source } = command {
            return probe_torrent_command(self, &source);
        }
        if let CoreCommand::SelectTorrentFiles { source, selections } = command {
            return select_torrent_files_command(self, &source, &selections);
        }
        if let CoreCommand::GetTaskTorrentFiles { task_id } = command {
            return task_torrent_files(self, &task_id);
        }
        if let CoreCommand::SetTaskTorrentFiles {
            task_id,
            selections,
        } = command
        {
            return set_task_torrent_files(self, &task_id, &selections);
        }
        if let CoreCommand::AcceptHandoff {
            handoff_id,
            filename,
            download_dir,
            trusted_ui,
            allow_duplicate,
            start_paused,
            queue_id,
            spec_override,
        } = command
        {
            return self.accept_handoff_command(
                handoff_id,
                filename,
                download_dir,
                trusted_ui,
                allow_duplicate,
                start_paused,
                queue_id,
                spec_override,
            );
        }
        if let CoreCommand::RejectHandoff {
            handoff_id,
            suppress_site_kind,
        } = command
        {
            let _handoff_guard = self.enter_in_flight_handoff(&handoff_id)?;
            if suppress_site_kind {
                self.persist_handoff_suppression(&handoff_id)?;
            }
            let events = self.dispatch_inner(CoreCommand::RejectHandoff {
                handoff_id,
                suppress_site_kind,
            })?;
            let _ = self
                .lock()
                .and_then(|mut core| core.store_mut().gc_orphan_credentials(60_000));
            return Ok(events);
        }
        if let CoreCommand::PresentHandoff {
            handoff_id,
            ok,
            presenter_id,
        } = command
        {
            return self.present_handoff_command(handoff_id, ok, presenter_id);
        }
        if let CoreCommand::RequestMediaPush { request } = command {
            return self.request_media_push(request);
        }
        if let CoreCommand::ResolveMediaPush {
            request_id,
            status,
            message,
            location,
        } = command
        {
            return self.resolve_media_push(&request_id, &status, &message, &location);
        }
        if let CoreCommand::AssignQueue { task_ids, queue_id } = command {
            let queue_id = queue_id.trim().to_string();
            if task_ids.is_empty() || task_ids.len() > 10_000 {
                return Err("请选择要移动的任务".into());
            }
            if !self
                .settings()?
                .queue_profiles
                .iter()
                .any(|profile| profile.id == queue_id)
            {
                return Err("目标队列不存在".into());
            }
            let events = self.dispatch_inner(CoreCommand::AssignQueue { task_ids, queue_id })?;
            self.start_next_queued(false)?;
            return Ok(events);
        }
        if let CoreCommand::ControlCast { action } = command {
            return cast_control_events(self, &action, None);
        }
        if let CoreCommand::CreateTask { spec } = command {
            self.require_legal()?;
            let explicit = ExplicitTaskSpecOverrides::from_raw(&spec);
            let (spec, explicit_proxy) =
                self.apply_defaults_to_spec_with_explicit_proxy(spec, false)?;
            return self.create_prepared_task_with_explicit(spec, &explicit, &explicit_proxy);
        }
        self.dispatch_inner(command)
    }

    fn create_prepared_task_with_explicit(
        &self,
        spec: TaskSpec,
        explicit: &ExplicitTaskSpecOverrides,
        parent_explicit_proxy: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let parent_url = spec.url.clone();
        let mut events = Vec::new();
        for (item, item_ep, torrent_file_count) in self.expand_create_with_explicit_and_proxy(
            spec,
            explicit,
            parent_explicit_proxy,
            false,
        )? {
            let child_explicit = if item.url == parent_url {
                explicit.headers.clone()
            } else {
                explicit.for_child_headers(&parent_url, &item.url)
            };
            events.extend(self.dispatch_created_for_handoff_with_explicit(
                item,
                None,
                &child_explicit,
                &item_ep,
                torrent_file_count,
            )?);
        }
        self.start_next_queued(false)?;
        Ok(events)
    }

    #[allow(dead_code)]
    fn expand_create(&self, spec: TaskSpec) -> Result<Vec<TaskSpec>, String> {
        let explicit = ExplicitTaskSpecOverrides::default();
        let ep = self.uncollapsed_proxy_for_ephemeral_spec(&spec)?;
        self.expand_create_with_explicit_and_proxy(spec, &explicit, &ep, false)
            .map(|items| items.into_iter().map(|(item, _, _)| item).collect())
    }

    fn expand_create_with_explicit_and_proxy(
        &self,
        spec: TaskSpec,
        explicit: &ExplicitTaskSpecOverrides,
        parent_explicit_proxy: &str,
        trust_download_dir: bool,
    ) -> Result<Vec<(TaskSpec, String, Option<usize>)>, String> {
        if spec.local_source_path.is_some() {
            return Ok(vec![(spec, String::new(), None)]);
        }
        let (auto, dirs) = {
            let core = self.lock()?;
            (
                core.store().setting_bool("auto_category_dirs", false)?,
                crate::category::parse_category_dirs(
                    &core.store().setting_string("browser_category_dirs", "")?,
                ),
            )
        };
        if let Some(imported) = crate::task_export::import_tasks_from_source(&spec.url)? {
            let settings = self.settings()?;
            let download_dir = settings.download_dir;
            return imported
                .into_iter()
                .map(|mut imported| {
                    reject_path_escape(&imported.download_dir)?;
                    // 导出的绝对目录可能属于另一台电脑；导入不能越过当前下载根目录。
                    if constrain_untrusted_download_dir(&imported.download_dir, &download_dir)
                        .is_err()
                    {
                        imported.download_dir.clear();
                    }
                    if !settings
                        .queue_profiles
                        .iter()
                        .any(|queue| queue.id == imported.queue_id)
                    {
                        imported.queue_id = crate::DEFAULT_QUEUE_ID.into();
                    }
                    imported.allow_duplicate = spec.allow_duplicate;
                    imported.start_paused = spec.start_paused;
                    if !crate::net_policy::url_allowed(&imported.url, &settings.allowed_hosts) {
                        return Err("地址不在允许的域名白名单中".into());
                    }
                    imported.mirrors.retain(|m| {
                        crate::http_engine::http_fetch_url_allowed(m)
                            && crate::net_policy::url_allowed(m, &settings.allowed_hosts)
                    });
                    let (imported, imported_ep) =
                        self.apply_defaults_to_spec_with_explicit_proxy(imported, false)?;
                    let (imported, torrent_file_count) = validate_torrent_spec_with_policy(
                        self,
                        imported,
                        &imported_ep,
                        settings.bt_enable_dht,
                    )?;
                    Ok((imported, imported_ep, torrent_file_count))
                })
                .collect();
        }
        let settings = self.settings()?;
        let enable_dht = settings.bt_enable_dht;
        let parent_url = spec.url.clone();
        self.expand_new_sources(spec, parent_explicit_proxy, auto, &dirs)?
            .into_iter()
            .map(|mut child| {
                let child_ep = if child.url != parent_url {
                    let preserved_bilibili_referer = child
                        .headers
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("referer"))
                        .map(|(_, value)| value.clone());
                    child.proxy = explicit.proxy.clone();
                    child.concurrency = explicit.concurrency;
                    child.speed_limit_kib = explicit.speed_limit_kib;
                    child.headers = explicit.for_child_headers(&parent_url, &child.url);
                    if let Some(referer) = preserved_bilibili_referer {
                        if is_bilibili_cdn_host(&parent_url)
                            && is_bilibili_cdn_host(&child.url)
                            && !child
                                .headers
                                .keys()
                                .any(|key| key.eq_ignore_ascii_case("referer"))
                        {
                            child.headers.insert("Referer".into(), referer);
                        }
                    }
                    if child.crawl_resource_key.is_empty() {
                        child.download_dir = explicit.download_dir.clone();
                        child.work_dir = explicit.work_dir.clone();
                    }
                    let (resolved_child, resolved_ep) =
                        self.apply_defaults_to_spec_with_explicit_proxy(child, trust_download_dir)?;
                    child = resolved_child;
                    if child.resource_kind != crate::ResourceKind::Torrent
                        && child.crawl_resource_key.is_empty()
                    {
                        child.download_dir = crate::category::resolve_category_dir(
                            &child.download_dir,
                            &child.filename,
                            &child.url,
                            child.resource_kind,
                            auto,
                            &dirs,
                        );
                    }
                    resolved_ep
                } else {
                    parent_explicit_proxy.to_string()
                };
                if !crate::net_policy::url_allowed(&child.url, &settings.allowed_hosts) {
                    return Err("地址不在允许的域名白名单中".into());
                }
                child.mirrors.retain(|mirror| {
                    crate::http_engine::http_fetch_url_allowed(mirror)
                        && crate::net_policy::url_allowed(mirror, &settings.allowed_hosts)
                });
                let (mut child, torrent_file_count) =
                    validate_torrent_spec_with_policy(self, child, &child_ep, enable_dht)?;
                if child.resource_kind == crate::ResourceKind::Torrent
                    && child.crawl_resource_key.is_empty()
                {
                    child.download_dir = crate::category::resolve_category_dir(
                        &child.download_dir,
                        &child.filename,
                        &child.url,
                        child.resource_kind,
                        auto,
                        &dirs,
                    );
                }
                reject_path_escape(&child.download_dir)?;
                if explicit.work_dir.is_empty()
                    && settings.temp_dir.trim().is_empty()
                    && child.crawl_resource_key.is_empty()
                {
                    child.work_dir = child.download_dir.clone();
                }
                reject_path_escape(&child.work_dir)?;
                Ok((child, child_ep, torrent_file_count))
            })
            .collect()
    }

    fn expand_new_sources(
        &self,
        spec: TaskSpec,
        parent_explicit_proxy: &str,
        auto: bool,
        dirs: &crate::category::CategoryDirs,
    ) -> Result<Vec<TaskSpec>, String> {
        if let Some(links) = crate::link_file::expand_source(&spec.url)? {
            let mut specs = Vec::new();
            for url in links.urls {
                if reject_task_url(&url).is_err() {
                    continue;
                }
                if crate::looks_like_metalink(&url) {
                    specs.extend(specs_from_metalink(&url, &spec, auto, dirs)?);
                } else {
                    specs.push(spec_from_url(
                        &spec,
                        &url,
                        &spec.filename,
                        auto,
                        dirs,
                        links.kind,
                    ));
                }
            }
            if specs.is_empty() {
                return Err("本地文件里没有可下载链接".into());
            }
            return Ok(specs);
        }
        if is_importable_local_path(&spec.url) {
            return Err("本地文件不存在或无法导入".into());
        }
        if spec.harvest {
            let (hydrated, replay) = hydrate_replay_headers(&self.core(), spec.clone())?;
            let fetch_headers = hydrated
                .headers
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>();
            let proxy = self.transfer_proxy(&spec.proxy)?;
            let (_, body) = self.with_explicit_network_policy(parent_explicit_proxy, || {
                with_replay_json(&replay, || {
                    crate::http_engine::fetch_bytes_limited(
                        &spec.url,
                        &fetch_headers,
                        &proxy,
                        1024 * 1024,
                    )
                    .map_err(|error| error.to_string())
                })
            })?;
            let text = String::from_utf8_lossy(&body);
            if crate::looks_like_metalink(&text) {
                return specs_from_metalink(&text, &spec, auto, dirs);
            }
            let links = crate::harvest_html(&text, &spec.url);
            if links.is_empty() {
                return Err("页面没有可下载链接".into());
            }
            return Ok(links
                .into_iter()
                .filter(|link| reject_task_url(&link.url).is_ok())
                .map(|link| spec_from_url(&spec, &link.url, &link.filename, auto, dirs, None))
                .collect());
        }
        if crate::looks_like_metalink(&spec.url) {
            return specs_from_metalink(&spec.url, &spec, auto, dirs);
        }
        let lower = spec.url.to_ascii_lowercase();
        if lower.ends_with(".meta4") || lower.ends_with(".metalink") {
            let (hydrated, replay) = hydrate_replay_headers(&self.core(), spec.clone())?;
            let fetch_headers = hydrated
                .headers
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>();
            let proxy = self.transfer_proxy(&spec.proxy)?;
            let (_, body) = self.with_explicit_network_policy(parent_explicit_proxy, || {
                with_replay_json(&replay, || {
                    crate::http_engine::fetch_bytes_limited(
                        &spec.url,
                        &fetch_headers,
                        &proxy,
                        1024 * 1024,
                    )
                    .map_err(|error| error.to_string())
                })
            })?;
            return specs_from_metalink(&String::from_utf8_lossy(&body), &spec, auto, dirs);
        }
        Ok(vec![spec_from_url(
            &spec,
            &spec.url,
            &spec.filename,
            auto,
            dirs,
            None,
        )])
    }

    #[allow(dead_code)]
    fn dispatch_created(&self, spec: TaskSpec) -> Result<Vec<EventEnvelope>, String> {
        self.dispatch_created_for_handoff(spec, None)
    }

    #[allow(dead_code)]
    fn dispatch_created_for_handoff(
        &self,
        spec: TaskSpec,
        expected_handoff_id: Option<&str>,
    ) -> Result<Vec<EventEnvelope>, String> {
        let ep = self.uncollapsed_proxy_for_ephemeral_spec(&spec)?;
        self.dispatch_created_for_handoff_with_explicit(
            spec,
            expected_handoff_id,
            &BTreeMap::new(),
            &ep,
            None,
        )
    }

    fn dispatch_created_for_handoff_with_explicit(
        &self,
        spec: TaskSpec,
        expected_handoff_id: Option<&str>,
        explicit_headers: &BTreeMap<String, String>,
        explicit_proxy: &str,
        torrent_file_count: Option<usize>,
    ) -> Result<Vec<EventEnvelope>, String> {
        let start_paused = spec.start_paused;
        let mut spec = seal_spec_secrets_with_explicit(self, spec, explicit_headers)?;
        let (task_id, status) = {
            let mut core = self.lock()?;
            if let Some(handoff_id) = expected_handoff_id {
                if core.pending_handoff(handoff_id).is_none() {
                    return Err("接管请求不存在或已过期".into());
                }
            }
            let lookup = crate::url_credentials::redact_urls(spec.clone())?;
            let duplicate = if lookup.local_source_path.is_none() && !lookup.allow_duplicate {
                Self::duplicate_of_with_torrent_file_count(&core, &lookup, torrent_file_count)
            } else {
                None
            };
            // Duplicate lookup and durable creation share one lock. Concurrent
            // clients must not both commit after observing an absent task.
            match duplicate {
                Some(duplicate) => {
                    // A reused task keeps its original route. Only an admitted proxy may rotate its password.
                    spec.proxy.clear();
                    core.store().sanitize_urls(spec)?;
                    duplicate
                }
                None => {
                    let events = core.handle(CoreCommand::CreateTask { spec })?;
                    for envelope in &events {
                        if let CoreEvent::TaskCreated { snapshot } = &envelope.event {
                            core.set_task_explicit_proxy(&snapshot.task_id, explicit_proxy)?;
                        }
                    }
                    return Ok(events);
                }
            }
        };
        self.reuse_duplicate(task_id, &status, start_paused)
    }

    fn import_curl_command(
        &self,
        command: &str,
        mut spec: TaskSpec,
    ) -> Result<Vec<EventEnvelope>, String> {
        let parsed = crate::parse_curl_command(command)?
            .ok_or_else(|| "输入内容不是 cURL 命令".to_string())?;
        let mut request_headers = parsed.headers;
        merge_headers_case_insensitive(&mut request_headers, spec.headers);
        spec.headers = BTreeMap::new();
        let mut replay = serde_json::Map::new();
        if !parsed.body.is_empty() {
            replay.insert(
                "request_body".into(),
                Value::String(STANDARD.encode(parsed.body.as_bytes())),
            );
        }
        let referer = take_header(&mut request_headers, "referer")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.referer);
        if !referer.is_empty() {
            replay.insert("referer".into(), Value::String(referer));
        }
        let origin = take_header(&mut request_headers, "origin")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.origin);
        if !origin.is_empty() {
            replay.insert("origin".into(), Value::String(origin));
        }
        let cookie = take_header(&mut request_headers, "cookie")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.cookie);
        if !cookie.is_empty() {
            replay.insert("cookie".into(), Value::String(cookie));
        }
        let user_agent = take_header(&mut request_headers, "user-agent")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(parsed.user_agent);
        if !user_agent.is_empty() {
            replay.insert("user_agent".into(), Value::String(user_agent));
        }
        if !request_headers.is_empty() {
            replay.insert(
                "request_headers".into(),
                serde_json::to_value(request_headers)
                    .map_err(|error| format!("编码 cURL 请求头失败: {error}"))?,
            );
        }
        let credential_ref = if replay.is_empty() {
            None
        } else {
            let json = Value::Object(replay).to_string();
            let blob = if cfg!(windows) {
                CredentialVault.protect(&json)?
            } else {
                json
            };
            let credential_ref = format!(
                "curl-{:x}-{:x}",
                simple_hash(&parsed.url),
                simple_hash(command)
            );
            self.store_credential(&credential_ref, &blob, "browser_replay")?;
            Some(credential_ref)
        };
        spec.url = parsed.url;
        spec.request_method = parsed.method;
        spec.body_path.clear();
        spec.credential_ref = credential_ref;
        self.dispatch(CoreCommand::CreateTask { spec })
    }

    fn worker_is_active(&self, task_id: &str) -> Result<bool, String> {
        Ok(self
            .active
            .lock()
            .map_err(|_| "v7 worker registry poisoned".to_string())?
            .contains(task_id))
    }

    fn cancel_and_wait(&self, task_id: &str) -> Result<(), String> {
        if !self.worker_is_active(task_id)? {
            return Ok(());
        }
        self.dispatch_inner(CoreCommand::TaskAction {
            task_id: task_id.to_string(),
            action: "cancel".into(),
        })?;
        self.wait_for_worker_stop(task_id)
    }

    fn wait_for_worker_stop(&self, task_id: &str) -> Result<(), String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while self.worker_is_active(task_id)? {
            #[cfg(test)]
            if let Ok(mut sender) = self.worker_wait_started.lock() {
                if let Some(sender) = sender.take() {
                    let _ = sender.send(());
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err("等待下载 worker 停止超时".into());
            }
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    fn dispatch_inner(&self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String> {
        let mut _deleting_guard = None;
        if let CoreCommand::TaskAction { task_id, action } = &command {
            if matches!(action.as_str(), "start" | "resume" | "retry") {
                if self.update_shutdown.load(Ordering::SeqCst) {
                    return Err("下载引擎正在准备退出，暂不启动新任务".into());
                }
                if self.is_task_deleting(task_id)? {
                    return Err("任务正在删除中".into());
                }
                self.require_legal()?;
            }
            if action == "open" {
                return open_completed(self, task_id, false).map(|_| Vec::new());
            }
            if action == "open_folder" {
                return open_completed(self, task_id, true).map(|_| Vec::new());
            }
            if action == "launch" {
                return open_completed(self, task_id, false).map(|_| Vec::new());
            }
            if action == "copy_file" {
                return copy_completed_file(self, task_id);
            }
            if action == "drag_file" {
                return drag_completed_file(self, task_id);
            }
            if let Some(limit) = action.strip_prefix("speed:") {
                return set_task_speed(self, task_id, limit.parse().unwrap_or(0));
            }
            if let Some(url) = action.strip_prefix("refresh:") {
                return refresh_task_request(self, task_id, url, "", true);
            }
            if action == "push_tvbox" {
                return push_task_tvbox(self, task_id);
            }
            if action == "queue_top" {
                return self.dispatch_inner(CoreCommand::PlaceQueue {
                    task_id: task_id.clone(),
                    before_id: "^".into(),
                });
            }
            if action == "queue_bottom" {
                return self.dispatch_inner(CoreCommand::PlaceQueue {
                    task_id: task_id.clone(),
                    before_id: String::new(),
                });
            }
            if action == "queue_up" {
                return self.dispatch_inner(CoreCommand::ReorderQueue {
                    task_id: task_id.clone(),
                    delta: -1,
                });
            }
            if action == "queue_down" {
                return self.dispatch_inner(CoreCommand::ReorderQueue {
                    task_id: task_id.clone(),
                    delta: 1,
                });
            }
            if action == "delete_files" || action == "delete" {
                _deleting_guard = Some(self.enter_deleting_task(task_id)?);
            }
            if action == "delete_files" {
                self.clear_armed_refresh_for_task(task_id);
                self.cancel_and_wait(task_id)?;
                self.delete_task_files(task_id)?;
                crate::net_policy::clear_scoped_limit(&format!("task:{task_id}"));
                if let Ok(mut map) = self.retries.lock() {
                    map.remove(task_id);
                }
            }
            if action == "delete" {
                self.clear_armed_refresh_for_task(task_id);
                self.cancel_and_wait(task_id)?;
                self.cleanup_task_cache(task_id)?;
                crate::net_policy::clear_scoped_limit(&format!("task:{task_id}"));
                if let Ok(mut map) = self.retries.lock() {
                    map.remove(task_id);
                }
            }
            if action == "delete_files" {
                let mut core = self.lock()?;
                let events = core.handle(CoreCommand::TaskAction {
                    task_id: task_id.clone(),
                    action: "delete".into(),
                })?;
                let _ = core.store_mut().gc_orphan_credentials(60_000);
                return Ok(events);
            }
        }
        if let CoreCommand::SetSetting { key, value } = command {
            self.set_setting(&key, value)?;
            return Ok(Vec::new());
        }
        if let CoreCommand::PlayTask { task_id } = &command {
            return play_task(self, task_id);
        }
        if let CoreCommand::CastTask { task_id } = &command {
            return cast_task(self, task_id);
        }
        if let CoreCommand::CastToDevice { task_id, device_id } = &command {
            return cast_to_device(self, task_id, device_id);
        }
        if let CoreCommand::ShareMedia {
            path,
            url,
            title,
            device_id,
            request_id,
        } = &command
        {
            return share_media(self, path, url, title, device_id, request_id);
        }
        if let CoreCommand::PlayerControl { action } = &command {
            return player_control_events(self, action, None);
        }
        if let CoreCommand::ProbeUrl { url, spec } = &command {
            return probe_command(self, url, spec.as_ref());
        }
        if let CoreCommand::DiscoverCastDevices { mode } = command {
            return discover_cast(self, &mode);
        }
        if let CoreCommand::CheckUpdate { silent } = command {
            return check_update(self, silent);
        }
        if let CoreCommand::DownloadUpdate = command {
            return download_update(self);
        }
        if let CoreCommand::InstallUpdate { workbench_pid } = command {
            return install_update(self, workbench_pid);
        }
        if let CoreCommand::OpenCompleted { task_id, folder } = &command {
            return open_completed(self, task_id, *folder).map(|_| Vec::new());
        }
        if matches!(command, CoreCommand::ConfirmPowerAction) {
            let confirmed = crate::power_action::confirm()?;
            return self.lock()?.emit(CoreEvent::Toast {
                level: "power_action_cleared".into(),
                message: if confirmed {
                    "已执行完成后电源动作"
                } else {
                    "没有待执行的电源动作"
                }
                .into(),
            });
        }
        if matches!(command, CoreCommand::CancelPowerAction) {
            let canceled = crate::power_action::cancel();
            return self.lock()?.emit(CoreEvent::Toast {
                level: "power_action_cleared".into(),
                message: if canceled {
                    "已取消完成后电源动作".into()
                } else {
                    "没有待执行的电源动作".into()
                },
            });
        }
        let (task_id, start_action) = match &command {
            CoreCommand::TaskAction { task_id, action } => {
                let start_action =
                    matches!(action.as_str(), "start" | "resume" | "retry").then(|| action.clone());
                (Some(task_id.clone()), start_action)
            }
            _ => (None, None),
        };
        if let (Some(task_id), Some(action)) = (task_id.as_deref(), start_action.as_deref()) {
            let should_wait = {
                let core = self.lock()?;
                core.snapshot(task_id)
                    .filter(|task| task.available_actions.iter().any(|item| item == action))
                    .is_some_and(|_| {
                        if matches!(action, "resume" | "retry") {
                            true
                        } else {
                            core.task_spec(task_id)
                                .and_then(|spec| TaskPaths::for_task(task_id, spec).ok())
                                .is_some_and(|paths| {
                                    !matches!(
                                        crate::http_engine::read_control(&paths.control),
                                        crate::http_engine::Control::Run
                                    )
                                })
                        }
                    })
            };
            if should_wait {
                self.wait_for_worker_stop(task_id)?;
            }
        }
        if let (Some(task_id), Some(action)) = (task_id.as_deref(), start_action.as_deref()) {
            let mut core = self.lock()?;
            let queue_profiles = load_queue_profiles(core.store())?;
            let deferred = core
                .snapshot(task_id)
                .filter(|task| task.available_actions.iter().any(|item| item == action))
                .is_some_and(|task| {
                    !task_schedule_allowed(task)
                        || !queue_profiles
                            .iter()
                            .find(|profile| profile.id == task.queue_id)
                            .is_some_and(queue_profile_allowed)
                });
            if deferred {
                if let Ok(mut map) = self.retries.lock() {
                    map.remove(task_id);
                }
                return core.defer_start_action(task_id, action);
            }
        }
        let mut start_accepted = false;
        let is_delete_action = matches!(
            &command,
            CoreCommand::TaskAction { action, .. } if action == "delete"
        );
        let events = {
            let mut core = self
                .core
                .lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?;
            if start_action.is_some() && self.update_shutdown.load(Ordering::SeqCst) {
                return Err("下载引擎正在准备退出，暂不启动新任务".into());
            }
            if let Some(task_id) = task_id.as_deref() {
                if start_action.is_some() && self.is_task_deleting(task_id)? {
                    return Err("任务正在删除中".into());
                }
                if let Some(action) = start_action.as_deref() {
                    start_accepted = core.snapshot(task_id).is_some_and(|task| {
                        task.available_actions.iter().any(|item| item == action)
                    });
                }
                if start_accepted {
                    if let Ok(mut map) = self.retries.lock() {
                        map.remove(task_id);
                    }
                    if let Some(spec) = core.task_spec(task_id).cloned() {
                        let paths = TaskPaths::for_task(task_id, &spec)?;
                        paths.prepare()?;
                        clear_internal_teardown_control(&paths.control);
                        paths.set_control("run")?;
                    }
                }
                if let CoreCommand::TaskAction { action, .. } = &command {
                    if action == "finish"
                        && core.snapshot(task_id).is_some_and(|task| {
                            task.available_actions
                                .iter()
                                .any(|action| action == "finish")
                        })
                    {
                        let spec = core.task_spec(task_id).ok_or("录制任务不存在")?;
                        TaskPaths::for_task(task_id, spec)?.set_control("finish")?;
                    }
                    // active 包含正在退出的 worker；仅无 worker 的排队任务可跳过文件控制。
                    let unpausable_live_file = action == "pause"
                        && core.snapshot(task_id).is_some_and(is_unpausable_live_file);
                    if matches!(action.as_str(), "pause" | "cancel")
                        && !unpausable_live_file
                        && self.worker_is_active(task_id)?
                    {
                        if let Some(spec) = core.task_spec(task_id).cloned() {
                            let paths = TaskPaths::for_task(task_id, &spec)?;
                            clear_internal_teardown_control(&paths.control);
                            paths.set_control(if action == "pause" {
                                "pause"
                            } else {
                                "cancel"
                            })?;
                        }
                    }
                    if matches!(action.as_str(), "delete" | "delete_file" | "delete_files") {
                        crate::net_policy::clear_scoped_limit(&format!("task:{task_id}"));
                    }
                }
            }
            let events = core.handle(command)?;
            if is_delete_action {
                let _ = core.store_mut().gc_orphan_credentials(60_000);
            }
            events
        };
        if start_accepted {
            if let Some(task_id) = task_id {
                self.spawn(task_id)?;
            }
        }
        Ok(events)
    }

    pub(crate) fn start_next_queued(&self, scheduled_only: bool) -> Result<(), String> {
        if self.update_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.require_legal().is_err() {
            return Ok(());
        }
        let mut attempted = HashSet::new();
        loop {
            let active_ids = self
                .active
                .lock()
                .map_err(|_| "download worker registry poisoned".to_string())?
                .clone();
            let deleting_ids = self
                .deleting_tasks
                .lock()
                .map_err(|_| "deleting task registry poisoned".to_string())?
                .clone();
            let tasks = self.raw_tasks()?;
            let mut profiles = self.settings()?.queue_profiles;
            profiles.sort_by_key(|profile| std::cmp::Reverse(profile.priority));
            let next = profiles.into_iter().find_map(|profile| {
                if !queue_profile_allowed(&profile) {
                    return None;
                }
                let active_count = tasks
                    .iter()
                    .filter(|task| {
                        task.queue_id == profile.id && active_ids.contains(&task.task_id)
                    })
                    .count();
                if active_count >= profile.max_active.max(1) as usize {
                    return None;
                }
                let mut queued: Vec<_> = tasks
                    .iter()
                    .filter(|task| {
                        task.queue_id == profile.id
                            && task.status == "queued"
                            && (!scheduled_only || !task.scheduled_start_at.is_empty())
                            && !active_ids.contains(&task.task_id)
                            && !deleting_ids.contains(&task.task_id)
                            && !attempted.contains(&task.task_id)
                            && task_schedule_allowed(task)
                    })
                    .collect();
                queued.sort_by_key(|task| (task.queue_index, task.task_id.clone()));
                queued.first().map(|task| task.task_id.clone())
            });
            let Some(next) = next else {
                return Ok(());
            };
            attempted.insert(next.clone());
            self.spawn(next)?;
        }
    }

    pub fn recover_startup(&self) -> Result<(), String> {
        let resume = {
            let mut core = self.lock()?;
            let _ = core.store_mut().gc_orphan_credentials(3_600_000);
            core.store()
                .setting_bool("resume_interrupted_on_startup", false)?
        };
        if self.update_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let tasks = self.raw_tasks()?;
        for task in tasks {
            if matches!(
                task.status.as_str(),
                "downloading" | "recording" | "merging" | "checking" | "parsing"
            ) {
                let status = if resume { "queued" } else { "paused" };
                // SQLite progress may lag behind the synced range checkpoint when
                // the process was killed. Reconcile before publishing recovery.
                let spec = self.lock()?.task_spec(&task.task_id).cloned();
                let saved = spec.as_ref().and_then(|spec| {
                    if spec.resource_kind != crate::ResourceKind::File
                        || spec.local_source_path.is_some()
                        || !crate::http_engine::http_fetch_url_allowed(&spec.url)
                    {
                        return None;
                    }
                    let paths = TaskPaths::for_task(&task.task_id, spec).ok()?;
                    if !paths
                        .progress
                        .with_file_name(crate::range_cache::FILE_NAME)
                        .is_file()
                    {
                        return None;
                    }
                    let (job, _) = build_job(&task.task_id, spec).ok()?;
                    crate::http_engine::checkpoint_progress(&job)
                });
                mark_progress(
                    &self.core,
                    &task.task_id,
                    saved.map_or(task.downloaded_bytes, |(bytes, _)| bytes),
                    saved.map(|(_, total)| total).or(task.total_bytes),
                    "waiting",
                    status,
                )?;
            }
        }
        if resume {
            self.start_next_queued(false)?;
        }
        Ok(())
    }

    pub fn pause_active_tasks(&self) -> Result<(), String> {
        self.pause_tasks(true).map(|_| ())
    }

    pub fn resume_paused_tasks(&self) -> Result<(), String> {
        if self.update_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let paused_ids: Vec<String> = self
            .lock()?
            .tasks()
            .into_iter()
            .filter(|task| task.status == "paused")
            .map(|task| task.task_id)
            .collect();
        let mut first_error = None;
        for task_id in paused_ids {
            if let Err(error) = self.dispatch_inner(CoreCommand::TaskAction {
                task_id,
                action: "resume".into(),
            }) {
                first_error.get_or_insert(error);
            }
        }
        if let Err(error) = self.start_next_queued(false) {
            first_error.get_or_insert(error);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    // 先暂停 queued，再向 worker 发控制，避免退出回调把尚未暂停的队列任务补位。
    // core -> active 是唯一嵌套锁顺序；启动路径在持有 active 时不获取 core。
    fn pause_tasks(&self, include_queued: bool) -> Result<Vec<String>, String> {
        let mut core = self.lock()?;
        let mut tasks = core.tasks();
        tasks.sort_by_key(|task| task.status != "queued");
        let mut interrupted = Vec::new();
        for task in tasks {
            let running = matches!(
                task.status.as_str(),
                "downloading" | "recording" | "merging" | "checking" | "parsing"
            );
            let has_worker = self.worker_is_active(&task.task_id)?;
            let interrupted_task = running || (task.status == "queued" && has_worker);
            if !interrupted_task && !(include_queued && task.status == "queued") {
                continue;
            }
            let stop_action = if is_unpausable_live_file(&task) {
                "finish"
            } else {
                "pause"
            };
            if has_worker {
                if let Some(spec) = core.task_spec(&task.task_id) {
                    TaskPaths::for_task(&task.task_id, spec)?.set_control(stop_action)?;
                }
            }
            core.handle(CoreCommand::TaskAction {
                task_id: task.task_id.clone(),
                action: stop_action.into(),
            })?;
            if interrupted_task {
                interrupted.push(task.task_id);
            }
        }
        Ok(interrupted)
    }

    pub(crate) fn pause_tasks_outside_schedule(&self) -> Result<(), String> {
        if self.update_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let profiles = self.settings()?.queue_profiles;
        for task in self.raw_tasks()? {
            if task_schedule_stop_due(&task, &profiles) {
                let stop_action = if is_unpausable_live_file(&task) {
                    "finish"
                } else {
                    "pause"
                };
                self.dispatch_inner(CoreCommand::TaskAction {
                    task_id: task.task_id,
                    action: stop_action.into(),
                })?;
            }
        }
        Ok(())
    }

    pub fn prepare_for_update(&self, timeout: Duration) -> Result<(), String> {
        self.prepare_for_update_tracking(timeout).map(|_| ())
    }

    fn prepare_for_update_tracking(&self, timeout: Duration) -> Result<Vec<String>, String> {
        self.update_shutdown.store(true, Ordering::SeqCst);
        // 退出不等于用户暂停全部队列；仅记住这次主动停止的运行任务。
        let interrupted = match self.pause_tasks(false) {
            Ok(interrupted) => interrupted,
            Err(error) => {
                self.update_shutdown.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let deadline = Instant::now() + timeout;
        loop {
            let active = self
                .active
                .lock()
                .map_err(|_| "下载任务注册表已损坏".to_string())?
                .len();
            if active == 0 {
                let mut core = self.lock()?;
                // 这是退出检查点，不发布新事件，也不推进运行态事件序号。
                let sequence = core.latest_sequence();
                let mut recovery = Vec::new();
                let mut tracked = Vec::new();
                for task_id in interrupted {
                    let Some(mut snapshot) = core
                        .snapshot(&task_id)
                        .filter(|task| task.status == "paused")
                        .cloned()
                    else {
                        continue;
                    };
                    // 仅持久化恢复意图：运行态仍 paused，避免同进程重新启动或被进度防回退覆盖。
                    snapshot.status = "downloading".into();
                    snapshot.available_actions =
                        vec!["pause".into(), "cancel".into(), "delete".into()];
                    tracked.push(task_id);
                    recovery.push(EventEnvelope {
                        sequence,
                        event: CoreEvent::TaskUpdated { snapshot },
                    });
                }
                if let Err(error) = core.store_mut().apply_events(&recovery) {
                    self.update_shutdown.store(false, Ordering::SeqCst);
                    return Err(error);
                }
                return Ok(tracked);
            }
            #[cfg(test)]
            if let Ok(mut sender) = self.worker_wait_started.lock() {
                if let Some(sender) = sender.take() {
                    let _ = sender.send(());
                }
            }
            if Instant::now() >= deadline {
                self.update_shutdown.store(false, Ordering::SeqCst);
                return Err(format!(
                    "仍有 {active} 个任务未完成断点保存，已取消升级；请稍后重试"
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub(crate) fn metadata_spec(&self, url: &str) -> Result<TaskSpec, String> {
        self.metadata_spec_with_explicit_proxy(url)
            .map(|(spec, _)| spec)
    }

    pub(crate) fn metadata_spec_with_explicit_proxy(
        &self,
        url: &str,
    ) -> Result<(TaskSpec, String), String> {
        self.apply_defaults_to_spec_with_explicit_proxy(
            TaskSpec {
                url: url.into(),
                ..TaskSpec::default()
            },
            false,
        )
    }

    pub(crate) fn with_explicit_network_policy<T>(
        &self,
        explicit_spec_proxy: &str,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let policy = network_policy_for_explicit(&self.core, explicit_spec_proxy)?;
        crate::net_policy::with_network_policy(Some(policy), work)
    }

    fn uncollapsed_proxy_for_ephemeral_spec(&self, spec: &TaskSpec) -> Result<String, String> {
        if spec.local_source_path.is_some() {
            return Ok(String::new());
        }
        let guard = self.lock()?;
        let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
        let raw_proxy_url = guard.store().setting_string("proxy_url", "")?;
        let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
        let raw_site_rules = guard.store().setting_string("site_rules", "")?;
        Ok(infer_uncollapsed_spec_proxy(
            &spec.url,
            &spec.proxy,
            &proxy_mode,
            &raw_proxy_url,
            &proxy_bypass,
            &raw_site_rules,
        ))
    }

    pub(crate) fn read_metadata(
        &self,
        spec: TaskSpec,
        range: Option<&str>,
        limit: u64,
        origin: Option<&str>,
    ) -> Result<crate::http_engine::MetadataResponse, String> {
        let explicit_proxy = self.uncollapsed_proxy_for_ephemeral_spec(&spec)?;
        let (spec, replay) = hydrate_replay_headers(&self.core(), spec)?;
        self.with_explicit_network_policy(&explicit_proxy, || {
            with_replay_json(&replay, || {
                crate::http_engine::read_metadata(&spec, range, limit, origin)
            })
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_defaults_to_spec(&self, spec: TaskSpec) -> Result<TaskSpec, String> {
        self.apply_defaults_to_spec_inner(spec, false)
    }

    fn transfer_proxy(&self, proxy: &str) -> Result<String, String> {
        self.lock()?.store().hydrate_proxy(proxy)
    }

    #[allow(dead_code)]
    fn apply_defaults_to_spec_inner(
        &self,
        spec: TaskSpec,
        trust_download_dir: bool,
    ) -> Result<TaskSpec, String> {
        self.apply_defaults_to_spec_with_explicit_proxy(spec, trust_download_dir)
            .map(|(resolved, _)| resolved)
    }

    fn apply_defaults_to_spec_with_explicit_proxy(
        &self,
        mut spec: TaskSpec,
        trust_download_dir: bool,
    ) -> Result<(TaskSpec, String), String> {
        validate_filename(&spec.filename)?;
        spec.url = spec
            .url
            .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
            .to_string();
        let client_dir = spec.download_dir.trim().to_string();
        if spec.local_source_path.is_none() {
            spec = apply_site_rules_to_spec(&self.core(), spec)?;
        }
        let settings = self.settings()?;
        if spec.queue_id.trim().is_empty() {
            spec.queue_id = crate::DEFAULT_QUEUE_ID.into();
        }
        if !settings
            .queue_profiles
            .iter()
            .any(|profile| profile.id == spec.queue_id)
        {
            return Err(format!("任务所属队列不存在: {}", spec.queue_id));
        }
        if !crate::net_policy::schedule_value_valid(&spec.scheduled_start_at)
            || !crate::net_policy::schedule_value_valid(&spec.scheduled_stop_at)
        {
            return Err("任务计划时间必须使用 HH:mm 或 RFC 3339 时间".into());
        }
        if spec.download_dir.trim().is_empty() {
            spec.download_dir = settings.download_dir.clone();
        }
        if client_dir.is_empty() || trust_download_dir {
            reject_path_escape(&spec.download_dir)?;
        } else {
            spec.download_dir =
                constrain_untrusted_download_dir(&client_dir, &settings.download_dir)?;
        }
        if spec.work_dir.trim().is_empty() {
            spec.work_dir = if settings.temp_dir.trim().is_empty() {
                spec.download_dir.clone()
            } else {
                settings.temp_dir.clone()
            };
        } else if !trust_download_dir {
            if settings.temp_dir.trim().is_empty() {
                spec.work_dir =
                    constrain_untrusted_download_dir(&spec.work_dir, &spec.download_dir).or_else(
                        |_| {
                            constrain_untrusted_download_dir(&spec.work_dir, &settings.download_dir)
                        },
                    )?;
            } else {
                spec.work_dir =
                    constrain_untrusted_download_dir(&spec.work_dir, &settings.temp_dir)?;
            }
        }
        reject_path_escape(&spec.work_dir)?;
        if !spec.body_path.trim().is_empty() {
            reject_path_escape(&spec.body_path)?;
            if !Path::new(&spec.body_path).is_file() {
                return Err("请求体文件不存在".into());
            }
        }
        spec.headers
            .retain(|key, value| header_value_allowed(key, value));
        spec.request_method = crate::http_engine::sanitize_http_method(&spec.request_method);
        if !header_value_allowed("ETag", &spec.etag) {
            spec.etag.clear();
        }
        if !header_value_allowed("Last-Modified", &spec.last_modified) {
            spec.last_modified.clear();
        }
        spec.mirrors.retain(|url| {
            crate::http_engine::http_fetch_url_allowed(url)
                && crate::net_policy::url_allowed(url, &settings.allowed_hosts)
        });
        if spec.proxy.trim().eq_ignore_ascii_case("__direct__") {
            spec.proxy = crate::net_policy::DIRECT_PROXY_SENTINEL.into();
        }
        if !crate::net_policy::proxy_route_sentinel(&spec.proxy) && !proxy_url_allowed(&spec.proxy)
        {
            return Err("代理地址无效".into());
        }
        let mut explicit_proxy = spec.proxy.trim().to_string();
        spec.audio_url = spec.audio_url.trim().to_string();
        if let Some(source_path) = spec.local_source_path.as_deref() {
            if spec.resource_kind != crate::ResourceKind::File {
                return Err("本地文件源只能用于普通文件任务".into());
            }
            if !spec.audio_url.is_empty() {
                return Err("本地文件源不支持附加音轨地址".into());
            }
            let path = validate_local_source_path(&spec.url, source_path, spec.expected_size)?;
            spec.local_source_path = Some(path.to_string_lossy().into_owned());
            spec.proxy.clear();
            explicit_proxy.clear();
        } else {
            let is_torrent = spec.resource_kind == crate::ResourceKind::Torrent
                || is_torrent_like_source(&spec.url);
            spec.proxy = if is_torrent
                && spec.proxy.trim().is_empty()
                && settings.proxy_mode.trim().eq_ignore_ascii_case("manual")
                && !settings.proxy_url.trim().is_empty()
            {
                settings.proxy_url.trim().to_string()
            } else {
                crate::net_policy::effective_proxy(
                    &settings.proxy_mode,
                    &settings.proxy_url,
                    &settings.proxy_bypass,
                    &spec.url,
                    &spec.proxy,
                )
            };
            reject_task_url(&spec.url)?;
            if !is_pre_expansion_container_source(&spec.url)
                && !crate::net_policy::url_allowed(&spec.url, &settings.allowed_hosts)
            {
                return Err("下载地址不在允许的域名范围内".into());
            }
            if !spec.audio_url.is_empty() {
                if !crate::http_engine::remote_resource_url_allowed(&spec.audio_url)
                    || !crate::http_engine::http_fetch_url_allowed(&spec.audio_url)
                {
                    return Err("音轨下载地址无效或不安全".into());
                }
                reject_task_url(&spec.audio_url)?;
                if !crate::net_policy::url_allowed(&spec.audio_url, &settings.allowed_hosts) {
                    return Err("音轨下载地址不在允许的域名范围内".into());
                }
                if spec.resource_kind == crate::ResourceKind::File {
                    spec.expected_size = None;
                    if !spec.filename.trim().is_empty() {
                        spec.filename =
                            hls_client::media_ext::normalize_mp4_filename(&spec.filename);
                    }
                }
            }
            if spec.resource_key.trim().is_empty() {
                spec.resource_key = crate::http_engine::canonical_url_key(&spec.url);
            }
        }
        if spec.concurrency == 0 {
            spec.concurrency = settings.default_concurrency.max(1) as u32;
        }
        if spec.allow_duplicate {
            // caller asked to keep a second copy
        } else if settings.allow_duplicate {
            spec.allow_duplicate = true;
        }
        if !settings.ffmpeg_path.trim().is_empty() {
            validate_helper_executable(&settings.ffmpeg_path, &["ffmpeg", "ffmpeg.exe"])?;
        }
        if !settings.default_user_agent.trim().is_empty()
            && header_value_allowed("User-Agent", &settings.default_user_agent)
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("user-agent"))
        {
            spec.headers
                .insert("User-Agent".into(), settings.default_user_agent);
        }
        if !settings.default_referer.trim().is_empty()
            && header_value_allowed("Referer", &settings.default_referer)
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("referer"))
        {
            spec.headers
                .insert("Referer".into(), settings.default_referer);
        }
        if !settings.default_origin.trim().is_empty()
            && header_value_allowed("Origin", &settings.default_origin)
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("origin"))
        {
            spec.headers
                .insert("Origin".into(), settings.default_origin);
        }
        let trimmed_url = spec.url.trim_start().to_ascii_lowercase();
        let is_http_url = trimmed_url.starts_with("http://") || trimmed_url.starts_with("https://");
        if spec.credential_ref.is_none() && is_http_url && self.default_cookie_configured()? {
            spec.credential_ref = Some(DEFAULT_COOKIE_CREDENTIAL_REF.into());
        }
        Ok((spec, explicit_proxy))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn duplicate_request_identity_matches(incoming: &TaskSpec, stored: &TaskSpec) -> bool {
        Self::duplicate_request_identity_matches_with_torrent_file_count(incoming, stored, None)
    }

    fn duplicate_request_identity_matches_with_torrent_file_count(
        incoming: &TaskSpec,
        stored: &TaskSpec,
        torrent_file_count: Option<usize>,
    ) -> bool {
        let method = |spec: &TaskSpec| {
            crate::http_engine::sanitize_http_method(&spec.request_method).to_ascii_uppercase()
        };
        let safe = |spec: &TaskSpec| {
            spec.credential_ref
                .as_deref()
                .is_none_or(|credential| credential.trim().is_empty())
                && spec.body_path.trim().is_empty()
                && method(spec) != "POST"
                && !spec.headers.keys().any(|name| sensitive_header_name(name))
        };
        let normalized_headers = |spec: &TaskSpec| {
            spec.headers
                .iter()
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        fn normalized_torrent_selection(spec: &TaskSpec) -> Vec<(u32, &str)> {
            let mut selected: Vec<(u32, &str)> = spec
                .torrent_selection
                .iter()
                .filter(|item| item.selected)
                .map(|item| (item.index, item.path.as_str()))
                .collect();
            selected.sort_unstable();
            selected
        }
        fn all_torrent_files_selected(spec: &TaskSpec, total_files: Option<usize>) -> bool {
            if spec.torrent_selection.is_empty() {
                return true;
            }
            let Some(total) = total_files.filter(|&count| count > 0) else {
                return false;
            };
            if spec.torrent_selection.len() != total
                || !spec.torrent_selection.iter().all(|item| item.selected)
            {
                return false;
            }
            let mut indices: Vec<u32> = spec
                .torrent_selection
                .iter()
                .map(|item| item.index)
                .collect();
            indices.sort_unstable();
            indices
                .iter()
                .enumerate()
                .all(|(expected, &actual)| actual == expected as u32)
        }
        let torrent_selection_matches = (all_torrent_files_selected(incoming, torrent_file_count)
            && all_torrent_files_selected(stored, torrent_file_count))
            || normalized_torrent_selection(incoming) == normalized_torrent_selection(stored);
        safe(incoming)
            && safe(stored)
            && incoming.resource_kind == stored.resource_kind
            && method(incoming) == method(stored)
            && normalized_headers(incoming) == normalized_headers(stored)
            && incoming.preferred_variant_id == stored.preferred_variant_id
            && incoming.preferred_bandwidth == stored.preferred_bandwidth
            && incoming.preferred_height == stored.preferred_height
            && incoming.preferred_audio == stored.preferred_audio
            && incoming.audio_url == stored.audio_url
            && torrent_selection_matches
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn duplicate_of(core: &PersistentCore, spec: &TaskSpec) -> Option<(String, String)> {
        Self::duplicate_of_with_torrent_file_count(core, spec, None)
    }

    fn duplicate_of_with_torrent_file_count(
        core: &PersistentCore,
        spec: &TaskSpec,
        torrent_file_count: Option<usize>,
    ) -> Option<(String, String)> {
        let without_password = |url: &str| {
            crate::duplicate::canonicalize_url(&hls_client::url_credentials::redact_ftp_passwords(
                url,
            ))
        };
        let want = without_password(&spec.url);
        if want.is_empty() {
            return None;
        }
        for task in core.tasks() {
            if let Some(stored) = core.task_spec(&task.task_id) {
                if without_password(&stored.url) == want
                    && Self::duplicate_request_identity_matches_with_torrent_file_count(
                        spec,
                        stored,
                        torrent_file_count,
                    )
                {
                    return Some((task.task_id, task.status));
                }
            }
        }
        None
    }

    fn reuse_duplicate(
        &self,
        task_id: String,
        status: &str,
        start_paused: bool,
    ) -> Result<Vec<EventEnvelope>, String> {
        // 先取出 spec 再释放 Core 锁；路径解析与成品存在性检查不在锁内进行。
        let (spec, task) = {
            let core = self.lock()?;
            (
                core.task_spec(&task_id).cloned(),
                core.snapshot(&task_id).cloned(),
            )
        };
        let output_missing = spec
            .and_then(|spec| TaskPaths::for_task(&task_id, &spec).ok())
            .map(|paths| !resolved_snapshot_output(task.as_ref(), &paths).exists())
            .unwrap_or(true);
        let action = crate::duplicate::suggest_duplicate_action(status, output_missing);
        match action {
            "resume" | "retry" | "start" if !start_paused => {
                let events = self.dispatch_inner(CoreCommand::TaskAction {
                    task_id: task_id.clone(),
                    action: action.into(),
                })?;
                self.start_next_queued(false)?;
                Ok(events)
            }
            "resume" | "retry" | "start" => self.lock()?.emit(CoreEvent::DuplicateOffered {
                task_id,
                action: "none".into(),
                output_missing,
                message: format!("已有相同链接任务（{status} / 已按暂停模式保留）"),
            }),
            other => self.lock()?.emit(CoreEvent::DuplicateOffered {
                task_id,
                action: other.into(),
                output_missing,
                message: format!("已有相同链接任务（{status} / {other}）"),
            }),
        }
    }

    fn require_legal(&self) -> Result<(), String> {
        let settings = self.settings()?;
        if settings.legal_accepted
            && (settings.legal_terms_version.is_empty()
                || settings.legal_terms_version == crate::LEGAL_TERMS_VERSION)
        {
            if settings.legal_terms_version.is_empty() {
                let _ = self.set_setting(
                    "legal_terms_version",
                    Value::String(crate::LEGAL_TERMS_VERSION.into()),
                );
            }
            return Ok(());
        }
        Err("legal terms not accepted".into())
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_handoff_command(
        &self,
        handoff_id: String,
        filename: String,
        download_dir: String,
        trusted_ui: bool,
        allow_duplicate: bool,
        start_paused: bool,
        queue_id: String,
        spec_override: Option<Box<TaskSpec>>,
    ) -> Result<Vec<EventEnvelope>, String> {
        let _handoff_guard = self.enter_in_flight_handoff(&handoff_id)?;
        self.require_legal()?;
        let download_dir = download_dir.trim().to_string();
        let trust_download_dir = trusted_ui && !download_dir.is_empty();
        if trust_download_dir {
            reject_path_escape(&download_dir)?;
        }
        let Some(offer) = self.lock()?.pending_handoff(&handoff_id) else {
            return Err("接管请求不存在或已过期".into());
        };
        let filename = if filename.trim().is_empty() {
            if offer.filename.trim().is_empty() {
                offer
                    .url
                    .split(['?', '#'])
                    .next()
                    .unwrap_or(&offer.url)
                    .rsplit('/')
                    .find(|part| !part.is_empty())
                    .unwrap_or("download")
                    .to_string()
            } else {
                offer.filename.clone()
            }
        } else {
            filename
        };
        let queue_id = queue_id.trim().to_string();
        let mut raw_spec = TaskSpec {
            url: offer.url.clone(),
            resource_kind: offer.resource_kind,
            local_source_path: offer.local_source_path.clone(),
            title: if offer.title.trim().is_empty() {
                filename.clone()
            } else {
                offer.title.clone()
            },
            filename,
            download_dir,
            start_paused,
            queue_id: if queue_id.is_empty() {
                crate::DEFAULT_QUEUE_ID.into()
            } else {
                queue_id
            },
            allow_duplicate: trusted_ui && allow_duplicate,
            preserve_existing_output: trusted_ui && allow_duplicate,
            request_method: offer.request_method.clone(),
            mime_type: offer.mime_type.clone(),
            credential_ref: offer.credential_ref.clone(),
            replay_context_ref: offer.replay_context_ref.clone(),
            expected_size: (offer.audio_url.trim().is_empty() && offer.size > 0)
                .then_some(offer.size),
            preferred_bandwidth: offer.preferred_bandwidth,
            preferred_height: offer.preferred_height,
            preferred_variant_id: offer.preferred_variant_id.clone(),
            source_page_url: offer.source_page_url.clone(),
            audio_url: offer.audio_url.clone(),
            resource_key: offer.resource_key.clone(),
            ..Default::default()
        };
        let from_editor_override = spec_override.is_some();
        let mut explicit = ExplicitTaskSpecOverrides {
            download_dir: raw_spec.download_dir.trim().to_string(),
            ..Default::default()
        };
        if let Some(override_spec) = spec_override {
            explicit = ExplicitTaskSpecOverrides::from_raw(&override_spec);
            if explicit.download_dir.is_empty() {
                explicit.download_dir = raw_spec.download_dir.trim().to_string();
            }
            let override_trimmed = override_spec.url.trim();
            if !override_trimmed.is_empty() {
                drop_cross_origin_task_secrets(&mut raw_spec, &offer.url, override_trimmed);
            }
            crate::core_runtime::merge_handoff_spec_override(
                &mut raw_spec,
                &offer.url,
                *override_spec,
            );
        }
        let (spec, parent_explicit_proxy) =
            self.apply_defaults_to_spec_with_explicit_proxy(raw_spec, trust_download_dir)?;
        let parent_url = spec.url.clone();
        let expanded = self.expand_create_with_explicit_and_proxy(
            spec,
            &explicit,
            &parent_explicit_proxy,
            trust_download_dir,
        )?;
        let mut events = Vec::new();
        for (index, (item, item_ep, torrent_file_count)) in expanded.into_iter().enumerate() {
            let guard_id = (index == 0).then_some(handoff_id.as_str());
            let child_explicit = if item.url == parent_url {
                explicit.headers.clone()
            } else {
                explicit.for_child_headers(&parent_url, &item.url)
            };
            events.extend(self.dispatch_created_for_handoff_with_explicit(
                item,
                guard_id,
                &child_explicit,
                &item_ep,
                torrent_file_count,
            )?);
        }
        self.start_next_queued(false)?;
        let has_committed_task = events.iter().any(|envelope| {
            matches!(
                &envelope.event,
                CoreEvent::TaskCreated { .. } | CoreEvent::TaskUpdated { .. }
            )
        });
        let has_duplicate_blocked = events
            .iter()
            .any(|envelope| matches!(&envelope.event, CoreEvent::DuplicateOffered { .. }));
        if from_editor_override && !has_committed_task && has_duplicate_blocked {
            return Ok(events);
        }
        let task_id = events.iter().find_map(|envelope| match &envelope.event {
            CoreEvent::TaskCreated { snapshot } | CoreEvent::TaskUpdated { snapshot } => {
                Some(snapshot.task_id.clone())
            }
            CoreEvent::DuplicateOffered { task_id, .. } => Some(task_id.clone()),
            _ => None,
        });
        let mut core = self.lock()?;
        events.extend(core.emit(CoreEvent::HandoffResolved {
            handoff_id: handoff_id.clone(),
            task_id,
        })?);
        // Only remove the live offer after its resolved row and event checkpoint commit.
        // A persistence failure must leave the offer retryable in this process.
        let _ = core.take_pending_handoff(&handoff_id);
        Ok(events)
    }

    fn present_handoff_command(
        &self,
        handoff_id: String,
        ok: bool,
        presenter_id: String,
    ) -> Result<Vec<EventEnvelope>, String> {
        if handoff_id.trim().is_empty() {
            return Err("接管请求缺少编号".into());
        }
        let presenter_id = presenter_id.trim();
        if ok && presenter_id.is_empty() {
            return Err("下载确认窗口缺少身份标识".into());
        }
        let mut core = self.lock()?;
        let mut updated = false;
        for encoded in core
            .store()
            .query_handoffs(Some(&handoff_id), None, false)?
        {
            let Ok(mut value) = serde_json::from_str::<Value>(&encoded) else {
                continue;
            };
            if value.get("id").and_then(Value::as_str) != Some(handoff_id.as_str()) {
                continue;
            }
            let current = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            if matches!(
                current,
                "accepted" | "rejected" | "canceled" | "expired" | "failed"
            ) {
                return Err("接管请求已结束".into());
            }
            let now = handoff_now_ms();
            let presentation = value
                .get("presentation")
                .and_then(Value::as_str)
                .unwrap_or("queued")
                .to_string();
            let owner = value
                .get("presentation_owner")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let lease_until = value
                .get("presentation_lease_until_ms")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let workbench_from = ok
                .then(|| presenter_id.strip_prefix("workbench:"))
                .flatten()
                .map(str::trim);
            if ok
                && workbench_from.is_none()
                && matches!(presentation.as_str(), "fallback" | "workbench")
            {
                return Err("接管请求已由主窗口处理".into());
            }
            if let Some(prev_presenter) = workbench_from {
                if !owner.is_empty()
                    && owner != prev_presenter
                    && owner != "workbench"
                    && lease_until > now
                {
                    return Err("接管请求已由另一个确认窗口处理".into());
                }
            } else if ok && !owner.is_empty() && owner != presenter_id && lease_until > now {
                return Err("接管请求已由另一个确认窗口处理".into());
            }
            if !ok && presenter_id.is_empty() && lease_until > now {
                return Err("下载确认窗口仍在处理该请求".into());
            }
            if !ok && !presenter_id.is_empty() && owner != presenter_id {
                return Err("接管请求不属于当前确认窗口".into());
            }
            if let Some(object) = value.as_object_mut() {
                if workbench_from.is_some() {
                    object.insert("presentation".into(), Value::String("workbench".into()));
                    object.insert(
                        "presentation_owner".into(),
                        Value::String("workbench".into()),
                    );
                    object.insert("presentation_lease_until_ms".into(), Value::from(0));
                } else if ok {
                    let next = if owner == presenter_id && presentation == "presenting" {
                        "presented"
                    } else if owner == presenter_id {
                        presentation.as_str()
                    } else {
                        "presenting"
                    };
                    object.insert("presentation".into(), Value::String(next.into()));
                    object.insert(
                        "presentation_owner".into(),
                        Value::String(presenter_id.into()),
                    );
                    object.insert(
                        "presentation_lease_until_ms".into(),
                        Value::from(now.saturating_add(HANDOFF_PRESENTER_LEASE_MS)),
                    );
                } else {
                    object.insert("presentation".into(), Value::String("fallback".into()));
                    object.insert(
                        "presentation_owner".into(),
                        Value::String("workbench".into()),
                    );
                    object.insert("presentation_lease_until_ms".into(), Value::from(0));
                    object.insert("status".into(), Value::String("pending".into()));
                }
            }
            let json = serde_json::to_string(&value)
                .map_err(|error| format!("encode handoff presentation {handoff_id}: {error}"))?;
            let created = value
                .get("created_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let task_id = value.get("task_id").and_then(Value::as_str);
            core.store_mut()
                .save_handoff(&handoff_id, &json, status, task_id, created)?;
            updated = true;
            break;
        }
        if !updated {
            return Err("接管请求不存在或已过期".into());
        }
        if !ok && updated {
            return core.emit(CoreEvent::UiShow {
                surface: "main".into(),
            });
        }
        Ok(Vec::new())
    }

    fn persist_handoff_suppression(&self, handoff_id: &str) -> Result<(), String> {
        let offer = self
            .lock()?
            .pending_handoff(handoff_id)
            .ok_or_else(|| "接管请求不存在或已过期".to_string())?;
        let host = offer
            .source_page_url
            .split_once("://")
            .map(|(_, tail)| tail)
            .unwrap_or(&offer.source_page_url)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('@')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err("来源网页地址无效，不能保存站点提示规则".into());
        }
        let kind = serde_json::to_value(offer.resource_kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "file".into());
        let mut core = self.lock()?;
        for encoded in core.store().query_handoffs(Some(handoff_id), None, false)? {
            let Ok(mut value) = serde_json::from_str::<Value>(&encoded) else {
                continue;
            };
            if value.get("id").and_then(Value::as_str) != Some(handoff_id) {
                continue;
            }
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "suppression".into(),
                    serde_json::json!({ "host": host, "kind": kind }),
                );
            }
            let json = serde_json::to_string(&value)
                .map_err(|error| format!("encode handoff suppression {handoff_id}: {error}"))?;
            let created = value
                .get("created_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let task_id = value.get("task_id").and_then(Value::as_str);
            core.store_mut()
                .save_handoff(handoff_id, &json, status, task_id, created)?;
            self.invalidate_settings_cache();
            return Ok(());
        }
        Err("接管请求持久记录不存在".into())
    }

    fn delete_task_files(&self, task_id: &str) -> Result<(), String> {
        let (spec, published) = {
            let core = self.lock()?;
            let spec = core
                .task_spec(task_id)
                .cloned()
                .ok_or_else(|| format!("unknown task {task_id}"))?;
            let completed = core
                .snapshot(task_id)
                .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"));
            let paths = TaskPaths::for_task(task_id, &spec)?;
            validate_owned_task_directory(&paths)?;
            let published = if completed || paths.task_dir().join("published.path").is_file() {
                Some(resolved_task_output(&core, task_id, &paths))
            } else {
                None
            };
            (spec, published)
        };
        let paths = TaskPaths::for_task(task_id, &spec)?;
        // 改名后的产物属于此任务，原始同名文件属于其他任务；未发布的任务没有成品可删。
        stop_task_player(self, task_id)?;
        if let Some(published) = published {
            if !published_path_allowed(&published, &paths) {
                return Err("拒绝删除任务输出根目录".into());
            }
            remove_task_artifact(&published)?;
        }
        remove_owned_task_directory(&paths, None)
    }

    fn cleanup_task_cache(&self, task_id: &str) -> Result<(), String> {
        let (paths, published) = {
            let core = self.lock()?;
            let spec = core
                .task_spec(task_id)
                .ok_or_else(|| format!("unknown task {task_id}"))?;
            let paths = TaskPaths::for_task(task_id, spec)?;
            let published = if paths.task_dir().join("published.path").is_file()
                || core
                    .snapshot(task_id)
                    .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"))
            {
                Some(resolved_task_output(&core, task_id, &paths))
            } else {
                None
            };
            (paths, published)
        };
        stop_task_player(self, task_id)?;
        remove_owned_task_directory(&paths, published.as_deref())
    }

    fn revert_unspawned_downloading_locked(
        &self,
        core: &mut PersistentCore,
        task_id: &str,
    ) -> Result<(), String> {
        if self.is_task_deleting(task_id)? || self.worker_is_active(task_id)? {
            return Ok(());
        }
        let progress = core
            .snapshot(task_id)
            .filter(|task| task.status == "downloading")
            .map(|task| (task.downloaded_bytes, task.total_bytes));
        if let Some((downloaded_bytes, total_bytes)) = progress {
            core.handle(CoreCommand::UpdateProgress {
                task_id: task_id.to_string(),
                downloaded_bytes,
                total_bytes,
                speed_bytes_per_sec: 0,
                stage: "waiting".into(),
                status: "queued".into(),
            })?;
        }
        Ok(())
    }

    fn revert_unspawned_downloading(&self, task_id: &str) -> Result<(), String> {
        if self.is_task_deleting(task_id)? {
            return Ok(());
        }
        let mut core = self.lock()?;
        self.revert_unspawned_downloading_locked(&mut core, task_id)
    }

    fn spawn(&self, task_id: String) -> Result<(), String> {
        if self.update_shutdown.load(Ordering::SeqCst) {
            let _ = self.revert_unspawned_downloading(&task_id);
            return Err("下载引擎正在准备覆盖升级，暂不启动新任务".into());
        }
        if self.is_task_deleting(&task_id)? {
            return Ok(());
        }
        // 状态检查、控制初始化和 worker 注册共用 core 锁，暂停不能漏掉尚未注册的启动。
        let mut core = self.lock()?;
        if self.is_task_deleting(&task_id)? {
            return Ok(());
        }
        if self.update_shutdown.load(Ordering::SeqCst) {
            self.revert_unspawned_downloading_locked(&mut core, &task_id)?;
            return Ok(());
        }
        let Some(snapshot) = core.snapshot(&task_id).cloned() else {
            return Ok(());
        };
        if !matches!(snapshot.status.as_str(), "queued" | "downloading") {
            return Ok(());
        }
        let spec = core.task_spec(&task_id).cloned();
        if !task_schedule_allowed(&snapshot)
            || spec.as_ref().is_some_and(|spec| {
                !crate::net_policy::scheduled_start_reached(&spec.scheduled_start_at)
                    || crate::net_policy::scheduled_stop_hit(&spec.scheduled_stop_at)
            })
        {
            self.revert_unspawned_downloading_locked(&mut core, &task_id)?;
            return Ok(());
        }
        let queue_id = snapshot.queue_id.clone();
        let profile = load_queue_profiles(core.store())?
            .into_iter()
            .find(|profile| profile.id == queue_id);
        let Some(profile) = profile else {
            self.revert_unspawned_downloading_locked(&mut core, &task_id)?;
            return Err(format!("任务所属队列不存在: {queue_id}"));
        };
        if !queue_profile_allowed(&profile) {
            self.revert_unspawned_downloading_locked(&mut core, &task_id)?;
            return Ok(());
        }
        let max = profile.max_active.max(1) as usize;
        {
            let active = self
                .active
                .lock()
                .map_err(|_| "download worker registry poisoned".to_string())?;
            if active.contains(&task_id) {
                return Ok(());
            }
            let active_in_queue = core
                .tasks()
                .iter()
                .filter(|task| task.queue_id == queue_id && active.contains(&task.task_id))
                .count();
            if active_in_queue >= max {
                drop(active);
                self.revert_unspawned_downloading_locked(&mut core, &task_id)?;
                return Ok(());
            }
        }
        if snapshot.status == "queued" {
            if let Some(spec) = spec.as_ref() {
                if let Err(error) = TaskPaths::for_task(&task_id, spec).and_then(|paths| {
                    paths.prepare().and_then(|_| {
                        clear_internal_teardown_control(&paths.control);
                        paths.set_control("run")
                    })
                }) {
                    // 无效目录只阻止当前任务，不能把它留在队列头阻塞所有后续下载。
                    core.report_failure(
                        &task_id,
                        task_failure_from_error(
                            &error,
                            "waiting",
                            &spec.url,
                            0,
                            spec.credential_ref.is_some(),
                        ),
                    )?;
                    return Ok(());
                }
            }
        }
        {
            let mut active = self
                .active
                .lock()
                .map_err(|_| "download worker registry poisoned".to_string())?;
            if !active.insert(task_id.clone()) {
                return Ok(());
            }
        }
        drop(core);
        crate::sleep_inhibit::set_active(true);
        let core = Arc::clone(&self.core);
        let active = Arc::clone(&self.active);
        let retries = Arc::clone(&self.retries);
        let coordinator = self.clone();
        thread::spawn(move || {
            let result = run_task_with_progress(Arc::clone(&core), &task_id);
            crate::net_policy::clear_scoped_limit(&format!("task:{task_id}"));
            if let Err(error) = result {
                let control = core
                    .lock()
                    .ok()
                    .and_then(|guard| guard.task_spec(&task_id).cloned())
                    .and_then(|spec| TaskPaths::for_task(&task_id, &spec).ok())
                    .map(|paths| {
                        let internal_teardown = take_internal_teardown_control(&paths.control);
                        let current = crate::http_engine::read_control(&paths.control);
                        if internal_teardown
                            && matches!(current, crate::http_engine::Control::Cancel)
                        {
                            crate::http_engine::Control::Run
                        } else {
                            current
                        }
                    })
                    .unwrap_or(crate::http_engine::Control::Run);
                let status = if matches!(control, crate::http_engine::Control::Cancel)
                    || error == "canceled"
                {
                    "canceled"
                } else if matches!(control, crate::http_engine::Control::Pause) || error == "paused"
                {
                    "paused"
                } else {
                    "failed"
                };
                let relay_core = Arc::clone(&core);
                // 结束事件的文件事实同样在取锁前采集（任务登记已随 worker 返回而注销）。
                let _facts = crate::progress_facts::prepare_for(&core, &task_id);
                let mut retired = false;
                let _ = core.lock().map(|mut core| {
                    // 先应用中继中排队的最后一次周期进度，结束状态基于最新字节数。
                    crate::progress_relay::flush_task_locked(&relay_core, &mut core, &task_id);
                    let mut reported_failure: Option<(u32, String)> = None;
                    if let Some(current) = core.snapshot(&task_id).cloned() {
                        let terminal_or_ignored = matches!(
                            current.status.as_str(),
                            "canceled" | "cancelled" | "completed" | "done"
                        ) || (current.status == "paused"
                            && status != "canceled");
                        if !terminal_or_ignored {
                            let downloaded = current.downloaded_bytes;
                            let total = current.total_bytes;
                            let stage = if status == "paused" {
                                "waiting".to_string()
                            } else if status == "failed" {
                                failure_stage(&current.stage, &error)
                            } else {
                                "finished".to_string()
                            };
                            if status == "failed" {
                                let attempt = {
                                    let mut map =
                                        retries.lock().unwrap_or_else(|error| error.into_inner());
                                    let slot = map.entry(task_id.clone()).or_insert(0);
                                    *slot = current.error_attempt.max(*slot).saturating_add(1);
                                    *slot
                                };
                                let (url, has_credential_ref) = core
                                    .task_spec(&task_id)
                                    .map(|spec| (spec.url.clone(), spec.credential_ref.is_some()))
                                    .unwrap_or_default();
                                let failure = task_failure_from_error(
                                    &error,
                                    &stage,
                                    &url,
                                    attempt,
                                    has_credential_ref,
                                );
                                let failure_code = failure.code.clone();
                                crate::record_runtime_log(
                                    "task_failed",
                                    serde_json::json!({
                                        "task_id": task_id, "stage": stage, "code": failure_code,
                                        "http_status": failure.http_status, "attempt": attempt,
                                        "downloaded_bytes": downloaded, "total_bytes": total,
                                    }),
                                );
                                let _ = core.report_failure(&task_id, failure);
                                reported_failure = Some((attempt, failure_code));
                            } else {
                                let _ = core.handle(CoreCommand::UpdateProgress {
                                    task_id: task_id.clone(),
                                    downloaded_bytes: downloaded,
                                    total_bytes: total,
                                    speed_bytes_per_sec: 0,
                                    stage: stage.clone(),
                                    status: status.into(),
                                });
                            }
                            // 常驻 Core 的启动器可能已关闭诊断管道；日志写失败不能污染任务锁。
                            let _ =
                                writeln!(std::io::stderr(), "v7 task {task_id} {status}: {error}");
                        }
                    }
                    // Remove the retiring worker under `core` lock (`core -> active` order)
                    // BEFORE auto-retry transitions status back to `"queued"`.
                    if let Ok(mut active_set) = active.lock() {
                        active_set.remove(&task_id);
                        crate::sleep_inhibit::set_active(!active_set.is_empty());
                        retired = true;
                    }
                    if let Some((attempt, failure_code)) = reported_failure {
                        let max = core
                            .store()
                            .setting_u64("auto_retry_failed_max", 0)
                            .unwrap_or(0);
                        // HTTP 引擎已经完成传输级重试。鉴权、失效地址、磁盘满、缺少 FFmpeg、
                        // DRM 保护、域名白名单与私网/代理策略等确定性错误不能在队列中自动死循环重排。
                        if u64::from(attempt) <= max
                            && max > 0
                            && !coordinator.update_shutdown.load(Ordering::SeqCst)
                            && !coordinator.is_task_deleting(&task_id).unwrap_or(false)
                            && is_auto_retryable_task_failure(&failure_code, &error)
                        {
                            if let Some(snap) = core.snapshot(&task_id).cloned() {
                                if !matches!(
                                    snap.status.as_str(),
                                    "paused" | "canceled" | "cancelled" | "completed" | "done"
                                ) {
                                    let _ = core.handle(CoreCommand::UpdateProgress {
                                        task_id: task_id.clone(),
                                        downloaded_bytes: snap.downloaded_bytes,
                                        total_bytes: snap.total_bytes,
                                        speed_bytes_per_sec: 0,
                                        stage: "waiting".into(),
                                        status: "queued".into(),
                                    });
                                }
                            }
                        }
                    } else if status == "canceled" {
                        if let Ok(mut map) = retries.lock() {
                            map.remove(&task_id);
                        }
                    }
                });
                if !retired {
                    if let Ok(mut active_set) = active.lock() {
                        active_set.remove(&task_id);
                        crate::sleep_inhibit::set_active(!active_set.is_empty());
                    }
                }
            } else {
                if let Ok(mut map) = retries.lock() {
                    map.remove(&task_id);
                }
                if let Ok(mut active_set) = active.lock() {
                    active_set.remove(&task_id);
                    crate::sleep_inhibit::set_active(!active_set.is_empty());
                }
            }
            let _ = coordinator.start_next_queued(false);
        });
        Ok(())
    }
}

fn load_queue_profiles(store: &crate::CoreStore) -> Result<Vec<QueueProfile>, String> {
    let raw = store.setting_string("queue_profiles", "")?;
    if !raw.trim().is_empty() {
        if let Ok(value) = serde_json::from_str::<Value>(&raw) {
            validate_queue_profiles(&value)?;
            return serde_json::from_value(value)
                .map_err(|error| format!("读取队列配置失败: {error}"));
        }
    }
    let auto_start = store.setting_bool("queue_auto_start_enabled", false)?;
    let auto_stop = store.setting_bool("queue_auto_stop_enabled", false)?;
    Ok(vec![QueueProfile {
        max_active: store.setting_u64("queue_max_active", 3)?.clamp(1, 64) as u32,
        schedule_enabled: auto_start && auto_stop,
        start_time: store.setting_string("queue_auto_start_time", "00:00")?,
        stop_time: store.setting_string("queue_auto_stop_time", "07:30")?,
        active_days: store.setting_string("queue_active_days", "1,2,3,4,5,6,7")?,
        completion_action: store.setting_string("completion_power_action", "none")?,
        ..QueueProfile::default()
    }])
}

fn task_schedule_allowed(task: &crate::TaskSnapshot) -> bool {
    crate::net_policy::scheduled_start_reached(&task.scheduled_start_at)
        && !crate::net_policy::scheduled_stop_hit(&task.scheduled_stop_at)
}

fn is_unpausable_live_file(task: &crate::TaskSnapshot) -> bool {
    task.status == "recording" && task.is_live && task.resource_kind == crate::ResourceKind::File
}

fn task_schedule_stop_due(task: &crate::TaskSnapshot, profiles: &[QueueProfile]) -> bool {
    matches!(
        task.status.as_str(),
        "downloading" | "recording" | "merging" | "checking" | "parsing"
    ) && (crate::net_policy::scheduled_stop_hit(&task.scheduled_stop_at)
        || profiles.iter().any(|profile| {
            profile.id == task.queue_id
                && profile.enabled
                && profile.schedule_enabled
                && !queue_profile_allowed(profile)
        }))
}

fn validate_torrent_spec_with_policy(
    coordinator: &CoreCoordinator,
    spec: TaskSpec,
    explicit_proxy: &str,
    enable_dht: bool,
) -> Result<(TaskSpec, Option<usize>), String> {
    if spec.resource_kind != crate::ResourceKind::Torrent {
        return Ok((spec, None));
    }
    let explicit_headers = spec.headers.clone();
    let (mut hydrated, replay) = hydrate_replay_headers(&coordinator.core, spec.clone())?;
    merge_headers_case_insensitive(&mut hydrated.headers, explicit_headers.clone());
    let replay = crate::credentials::apply_explicit_headers_to_replay_json(
        &replay,
        &spec.url,
        &explicit_headers,
    );
    let headers = hydrated.headers.into_iter().collect();
    let settings = coordinator.settings()?;
    let raw_probe_proxy = resolve_torrent_metadata_proxy(&settings, &spec.url, explicit_proxy);
    let probe_proxy = coordinator.transfer_proxy(&raw_probe_proxy)?;
    let scoped_replay = if is_http_source_url(&spec.url) {
        replay.as_str()
    } else {
        ""
    };
    let meta = coordinator.with_explicit_network_policy(explicit_proxy, || {
        with_replay_json(scoped_replay, || {
            crate::torrent_engine::probe_torrent_source(
                &spec.url,
                &headers,
                &probe_proxy,
                enable_dht,
            )
        })
    })?;
    let mut checked = spec;
    checked.filename = resolved_torrent_filename(&checked, &meta.name);
    if checked.title.trim().is_empty() {
        checked.title = checked.filename.clone();
    }
    checked.torrent_piece_count = meta.pieces.len() as u64;
    if !checked.torrent_selection.is_empty() {
        checked.torrent_selection =
            crate::torrent_engine::validate_torrent_selection(&meta, &checked.torrent_selection)?;
        checked.expected_size = Some(selected_torrent_bytes(
            &meta.files,
            &checked.torrent_selection,
        ));
    } else if meta.length > 0 {
        checked.expected_size = Some(meta.length);
    }
    let file_count = (!meta.files.is_empty()).then_some(meta.files.len());
    Ok((checked, file_count))
}

fn resolved_torrent_filename(spec: &TaskSpec, metadata_name: &str) -> String {
    let provisional = spec.filename.trim().is_empty()
        || spec.filename == safe_filename("", &spec.url)
        || (spec.url.starts_with("magnet:?")
            && spec.filename
                == provisional_task_name(&TaskSpec {
                    filename: String::new(),
                    ..spec.clone()
                }));
    safe_filename(
        if provisional {
            metadata_name
        } else {
            &spec.filename
        },
        &spec.url,
    )
}

fn current_progress(core: &Arc<Mutex<PersistentCore>>, task_id: &str) -> (u64, Option<u64>) {
    core.lock()
        .ok()
        .and_then(|mut locked| {
            // 读取前先应用中继里该任务排队的周期进度，避免随后的状态变化把字节数写回旧值。
            crate::progress_relay::flush_task_locked(core, &mut locked, task_id);
            locked
                .snapshot(task_id)
                .map(|task| (task.downloaded_bytes, task.total_bytes))
        })
        .unwrap_or((0, None))
}

fn run_task_with_progress(core: Arc<Mutex<PersistentCore>>, task_id: &str) -> Result<(), String> {
    let spec = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let net_policy = task_network_policy_context(&core, task_id, &spec)?;
    let spec = apply_site_rules_to_spec(&core, spec)?;
    let (spec, replay_json) = hydrate_replay_headers(&core, spec)?;
    let throttle = task_throttle_context(&core, task_id, &spec)?;
    crate::net_policy::configure_throttle_context(&throttle);
    crate::net_policy::with_network_policy(Some(net_policy), || {
        crate::net_policy::with_throttle_context(Some(throttle), || {
            run_task_with_throttle(core, task_id, spec, replay_json)
        })
    })
}

fn run_task_with_throttle(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: TaskSpec,
    replay_json: String,
) -> Result<(), String> {
    // 运行期间注册进程内控制令牌：引擎热路径不再每 50 ms 打开控制文件。
    let _control_registration = TaskPaths::for_task(task_id, &spec)
        .ok()
        .map(|paths| crate::task_control::register(&paths.control));
    // 运行期间登记任务路径：进度事件所需的文件事实由 worker 在取 Core 锁前采集。
    let _facts_registration = TaskPaths::for_task(task_id, &spec).ok().map(|paths| {
        crate::progress_facts::register(
            crate::progress_facts::core_key(&core),
            task_id,
            paths,
            &spec,
        )
    });
    if spec.local_source_path.is_some() {
        let paths = TaskPaths::for_task(task_id, &spec)?;
        paths.prepare()?;
        let payload = copy_local_source_payload(&core, task_id, &paths, &spec)?;
        return complete_payload(&core, task_id, &paths, &payload, &spec);
    }
    let headers: std::collections::HashMap<_, _> = spec
        .headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    match spec.resource_kind {
        crate::ResourceKind::Hls | crate::ResourceKind::Live => {
            let paths = TaskPaths::for_task(task_id, &spec)?;
            paths.prepare()?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "parsing", "parsing")?;
            let live = matches!(spec.resource_kind, crate::ResourceKind::Live);
            let (skip_ads, download_subtitles, live_max, remux_ts_to_mp4) = {
                let guard = core
                    .lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                (
                    guard.store().setting_bool("skip_ad_segments", true)?,
                    guard.store().setting_bool("download_subtitles", true)?,
                    guard.store().setting_u64("live_record_max_minutes", 0)?,
                    guard.store().setting_bool("hls_remux_ts_to_mp4", true)?,
                )
            };
            let url = spec.url.clone();
            let proxy = spec.proxy.clone();
            let headers = headers.clone();
            let task_dir = paths
                .output
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf();
            let control = paths.control.clone();
            let progress = paths.progress.clone();
            let options = crate::media::HlsDownloadOptions {
                live,
                concurrency: spec.concurrency.max(1) as usize,
                preferred_bandwidth: spec.preferred_bandwidth,
                preferred_height: spec.preferred_height,
                preferred_variant_id: spec.preferred_variant_id.clone(),
                preferred_audio: spec.preferred_audio.clone(),
                skip_ads,
                download_subtitles,
                live_max_minutes: live_max,
                progress: Some(progress.clone()),
                remux_ts_to_mp4,
            };
            let replay_json = replay_json.clone();
            let media_core = Arc::clone(&core);
            let media_task = task_id.to_owned();
            let merged = poll_media_progress(&core, task_id, &progress, move || {
                with_replay_json(&replay_json, || {
                    crate::media::download_hls_observed(
                        &url,
                        &headers,
                        &proxy,
                        &task_dir,
                        &control,
                        options,
                        |live| {
                            let (received, total) = current_progress(&media_core, &media_task);
                            mark_progress(
                                &media_core,
                                &media_task,
                                received,
                                total,
                                "transfer",
                                if live { "recording" } else { "downloading" },
                            )
                        },
                    )
                })
            })?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "merging", "merging")?;
            complete_payload(&core, task_id, &paths, &merged, &spec)
        }
        crate::ResourceKind::Dash => {
            let paths = TaskPaths::for_task(task_id, &spec)?;
            paths.prepare()?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "transfer", "downloading")?;
            let url = spec.url.clone();
            let proxy = spec.proxy.clone();
            let headers = headers.clone();
            let task_dir = paths
                .output
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf();
            let control = paths.control.clone();
            let progress = paths.progress.clone();
            let bandwidth = spec.preferred_bandwidth;
            let height = spec.preferred_height;
            let variant_id = spec.preferred_variant_id.clone();
            let (download_subtitles, default_concurrency) = {
                let guard = core
                    .lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                (
                    guard.store().setting_bool("download_subtitles", true)?,
                    guard.store().setting_u64("default_concurrency", 12)?,
                )
            };
            let concurrency = if spec.concurrency > 0 {
                (spec.concurrency as usize).clamp(1, 16)
            } else {
                (default_concurrency as usize).clamp(1, 16)
            };
            let audio_name = spec.preferred_audio.clone();
            let replay_json = replay_json.clone();
            let merged = poll_media_progress(&core, task_id, &progress, move || {
                with_replay_json(&replay_json, || {
                    crate::media::download_dash_selected(
                        &url,
                        &headers,
                        &proxy,
                        &task_dir,
                        &control,
                        bandwidth,
                        height,
                        &variant_id,
                        download_subtitles,
                        &audio_name,
                        concurrency,
                    )
                })
            })?;
            let (downloaded, total) = current_progress(&core, task_id);
            mark_progress(&core, task_id, downloaded, total, "merging", "merging")?;
            complete_payload(&core, task_id, &paths, &merged, &spec)
        }
        crate::ResourceKind::Ftp => {
            let paths = TaskPaths::for_task(task_id, &spec)?;
            paths.prepare()?;
            let url = core
                .lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?
                .store()
                .hydrate_url(&spec.url)?;
            let output = paths.output.clone();
            let control = paths.control.clone();
            let progress = paths.output.with_extension("progress.json");
            // 任务连接数沿用 HTTP 的设置；服务器支持 REST STREAM 时分段并行，否则单连接。
            let connections =
                (spec.concurrency.max(1) as usize).min(crate::ftp_engine::MAX_FTP_CONNECTIONS);
            let proxy = spec.proxy.clone();
            let _ = poll_media_progress(&core, task_id, &progress, move || {
                crate::ftp_engine::download_ftp_routed(
                    &url,
                    &output,
                    &control,
                    true,
                    connections,
                    &proxy,
                )
                .map(|_| output.clone())
            })?;
            complete_payload(&core, task_id, &paths, &paths.output, &spec)
        }
        crate::ResourceKind::Sftp => {
            let paths = TaskPaths::for_task(task_id, &spec)?;
            paths.prepare()?;
            let url = core
                .lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?
                .store()
                .hydrate_url(&spec.url)?;
            let output = paths.output.clone();
            let control = paths.control.clone();
            let progress = paths.output.with_extension("progress.json");
            let proxy = spec.proxy.clone();
            let _ = poll_media_progress(&core, task_id, &progress, move || {
                crate::sftp_engine::download_sftp_routed(&url, &output, &control, &proxy)
                    .map(|_| output.clone())
            })?;
            complete_payload(&core, task_id, &paths, &paths.output, &spec)
        }
        crate::ResourceKind::Torrent => {
            let mut paths = TaskPaths::for_task(task_id, &spec)?;
            paths.prepare()?;
            initialize_torrent_selection(&paths.torrent_selection, &spec.torrent_selection)?;
            let (torrent_options, metadata_proxy, proxy_bypass) = {
                let guard = core
                    .lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
                let proxy_url = guard.store().setting_string("proxy_url", "")?;
                let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
                let raw_meta_proxy = if spec.proxy.trim()
                    == crate::net_policy::DIRECT_PROXY_SENTINEL
                    || spec.proxy.trim().eq_ignore_ascii_case("__direct__")
                {
                    crate::net_policy::DIRECT_PROXY_SENTINEL.into()
                } else if is_http_source_url(&spec.url) {
                    crate::net_policy::effective_proxy(
                        &proxy_mode,
                        &proxy_url,
                        &proxy_bypass,
                        &spec.url,
                        &spec.proxy,
                    )
                } else {
                    spec.proxy.clone()
                };
                let metadata_proxy = guard.store().hydrate_proxy(&raw_meta_proxy)?;
                (
                    crate::torrent_engine::TorrentOptions {
                        upload_limit_kib: guard.store().setting_u64("bt_upload_limit_kib", 1024)?,
                        max_connections: guard
                            .store()
                            .setting_u64("bt_max_connections", 200)?
                            .clamp(10, 1000) as usize,
                        enable_dht: guard.store().setting_bool("bt_enable_dht", true)?,
                        selection_path: paths.torrent_selection.clone(),
                    },
                    metadata_proxy,
                    proxy_bypass,
                )
            };
            let (meta, latest_spec) = {
                let mut attempt = 0u8;
                loop {
                    let active_selection = {
                        let guard = core
                            .lock()
                            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                        guard
                            .task_spec(task_id)
                            .map(|item| item.torrent_selection.clone())
                            .unwrap_or_else(|| spec.torrent_selection.clone())
                    };
                    let telemetry_core = Arc::clone(&core);
                    let telemetry_task_id = task_id.to_string();
                    let mut telemetry_reporter =
                        move |telemetry: crate::torrent_engine::TorrentTelemetry| {
                            let Ok(mut guard) = telemetry_core.lock() else {
                                return;
                            };
                            let _ = guard.set_torrent_telemetry(
                                &telemetry_task_id,
                                telemetry.peer_count,
                                telemetry.seed_count,
                                telemetry.uploaded_bytes,
                                telemetry.upload_speed_bytes_per_sec,
                            );
                        };
                    let torrent_url = spec.url.clone();
                    let torrent_output = paths.output.clone();
                    let torrent_control = paths.control.clone();
                    let torrent_headers = headers.clone();
                    let torrent_proxy = spec.proxy.clone();
                    let torrent_meta_proxy = metadata_proxy.clone();
                    let torrent_bypass = proxy_bypass.clone();
                    let torrent_cache_file = paths.task_dir().join("source.torrent");
                    let torrent_replay = if is_http_source_url(&spec.url) {
                        replay_json.clone()
                    } else {
                        String::new()
                    };
                    let torrent_progress = crate::torrent_engine::progress_path(&torrent_output);
                    let options = torrent_options.clone();
                    let meta = poll_media_progress(&core, task_id, &torrent_progress, move || {
                        with_replay_json(&torrent_replay, || {
                            let (effective_source, effective_swarm_proxy) =
                                if is_http_source_url(&torrent_url)
                                    && torrent_meta_proxy != torrent_proxy
                                {
                                    let (status, bytes) = crate::http_engine::fetch_bytes_limited(
                                        &torrent_url,
                                        &torrent_headers,
                                        &torrent_meta_proxy,
                                        2 * 1024 * 1024,
                                    )
                                    .map_err(|error| error.to_string())?;
                                    if !matches!(status, 200 | 206) {
                                        return Err(format!("torrent metadata HTTP {status}"));
                                    }
                                    let parsed = crate::torrent_engine::parse_torrent_file(&bytes)?;
                                    let seeds_all_bypassed = !parsed.web_seeds.is_empty()
                                        && parsed.announce.is_empty()
                                        && parsed.hint_peers.is_empty()
                                        && parsed.web_seeds.iter().all(|seed| {
                                            crate::net_policy::url_bypassed(seed, &torrent_bypass)
                                        });
                                    if seeds_all_bypassed {
                                        fs::write(&torrent_cache_file, &bytes)
                                            .map_err(|error| error.to_string())?;
                                        (torrent_url.clone(), torrent_meta_proxy)
                                    } else {
                                        fs::write(&torrent_cache_file, &bytes)
                                            .map_err(|error| error.to_string())?;
                                        (
                                            torrent_cache_file.to_string_lossy().into_owned(),
                                            torrent_proxy,
                                        )
                                    }
                                } else {
                                    (torrent_url.clone(), torrent_proxy)
                                };
                            crate::torrent_engine::torrent_session().download_for_publication(
                                &effective_source,
                                &torrent_output,
                                &torrent_control,
                                &torrent_headers,
                                &effective_swarm_proxy,
                                options,
                                &mut telemetry_reporter,
                            )
                        })
                    })?;
                    let filename = resolved_torrent_filename(&spec, &meta.name);
                    paths.final_output = paths.final_output.with_file_name(&filename);
                    core.lock()
                        .map_err(|_| "v7 Core mutex poisoned".to_string())?
                        .set_task_filename(task_id, filename)?;
                    let (downloaded, total) = current_progress(&core, task_id);
                    mark_progress(&core, task_id, downloaded, total, "checking", "checking")?;
                    let latest_spec = {
                        let guard = core
                            .lock()
                            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
                        guard
                            .task_spec(task_id)
                            .cloned()
                            .unwrap_or_else(|| spec.clone())
                    };
                    ensure_publish_allowed(&paths.control)?;
                    if !meta.pieces.is_empty() {
                        match crate::torrent_engine::verify_selected_pieces(
                            &paths.output,
                            &meta,
                            &latest_spec.torrent_selection,
                            &paths.control,
                        ) {
                            Ok(()) => {}
                            Err(error)
                                if !matches!(error.as_str(), "paused" | "canceled")
                                    && attempt < 3
                                    && latest_spec.torrent_selection != active_selection =>
                            {
                                attempt += 1;
                                continue;
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    break (meta, latest_spec);
                }
            };
            if meta.multi_file {
                let destination = paths.final_output.clone();
                ensure_publish_allowed(&paths.control)?;
                let (published, bytes) = crate::torrent_engine::publish_torrent_directory(
                    &paths.output,
                    &destination,
                    &paths.control,
                    &meta,
                    &latest_spec.torrent_selection,
                    output_policy(&core).0 == "skip" && !latest_spec.preserve_existing_output,
                    |files, total| scan_payloads(&core, task_id, &paths, files, total),
                )?;
                remember_published(&paths, &published);
                finish_published_task(
                    &core,
                    task_id,
                    &paths,
                    &published,
                    Some(bytes),
                    &latest_spec,
                    false,
                )
            } else {
                complete_payload(&core, task_id, &paths, &paths.output, &latest_spec)
            }
        }
        crate::ResourceKind::File => run_http_file(core, task_id, spec, replay_json),
    }
}

fn copy_local_source_payload(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    spec: &TaskSpec,
) -> Result<PathBuf, String> {
    let source_path = spec
        .local_source_path
        .as_deref()
        .ok_or_else(|| "本地文件任务缺少源路径".to_string())?;
    let expected_size = spec
        .expected_size
        .ok_or_else(|| "本地文件任务缺少声明的文件大小".to_string())?;
    let source_path = validate_local_source_path(&spec.url, source_path, Some(expected_size))?;
    let mut source = fs::File::open(&source_path).map_err(|error| error.to_string())?;
    let initial = source.metadata().map_err(|error| error.to_string())?;
    let initial_path = fs::metadata(&source_path).map_err(|error| error.to_string())?;
    if !same_source_metadata(&initial, &initial_path) {
        return Err("本地源文件在打开时发生变化".into());
    }

    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&paths.output)
        .map_err(|error| error.to_string())?;
    let mut buffer = [0u8; 1024 * 1024];
    let mut copied = 0u64;
    loop {
        ensure_publish_allowed(&paths.control)?;
        let count = source
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        output
            .write_all(&buffer[..count])
            .map_err(|error| error.to_string())?;
        copied = copied.saturating_add(count as u64);
        // 每 MiB 一次的复制进度经中继合并，不再逐块抢 Core 锁。
        post_progress_speed(
            core,
            task_id,
            copied,
            Some(expected_size),
            0,
            "transfer",
            "downloading",
        );
    }
    ensure_publish_allowed(&paths.control)?;
    output.flush().map_err(|error| error.to_string())?;
    let final_handle = source.metadata().map_err(|error| error.to_string())?;
    let final_path = fs::metadata(&source_path).map_err(|error| error.to_string())?;
    if !same_source_metadata(&initial, &final_handle)
        || !same_source_metadata(&initial, &final_path)
    {
        return Err("本地源文件在复制期间发生变化".into());
    }
    if copied != expected_size {
        return Err(format!(
            "本地源复制大小不匹配: 声明 {expected_size} 字节，实际 {copied} 字节"
        ));
    }
    Ok(paths.output.clone())
}

fn same_source_metadata(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.is_file()
        && right.is_file()
        && left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
        && left.created().ok() == right.created().ok()
}

fn is_bilibili_cdn_host(url: &str) -> bool {
    let Some((_, rest)) = url.trim().split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, endpoint)| endpoint)
        .trim();
    let host = if let Some(after_bracket) = host_port.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim_end_matches('.')
    .to_ascii_lowercase();
    ["bilivideo.com", "bilivideo.cn", "hdslb.com", "bilibili.com"]
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

fn build_audio_track_headers(
    spec: &TaskSpec,
    video_headers: &HashMap<String, String>,
    audio_url: &str,
) -> HashMap<String, String> {
    let mut headers = video_headers.clone();
    let video_origin = crate::credentials::request_origin(&spec.url);
    let audio_origin = crate::credentials::request_origin(audio_url);
    if video_origin.is_empty() || audio_origin.is_empty() || video_origin != audio_origin {
        headers.retain(|name, _| !sensitive_header_name(name));
    }
    if is_bilibili_cdn_host(audio_url)
        && !spec.source_page_url.trim().is_empty()
        && header_value_allowed("Referer", spec.source_page_url.trim())
        && !headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("referer"))
    {
        headers.insert("Referer".into(), spec.source_page_url.trim().to_string());
    }
    headers
}

fn refresh_url_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (_, rest) = trimmed.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, endpoint)| endpoint)
        .trim();
    let host = if let Some(after_bracket) = host_port.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim_matches('.')
    .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn refresh_registrable_domain(host: &str) -> String {
    let trimmed = host.trim().trim_matches('.');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.parse::<std::net::IpAddr>().is_ok() {
        return trimmed.to_ascii_lowercase();
    }
    let parts: Vec<String> = trimmed
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect();
    if parts.len() <= 2 {
        return parts.join(".");
    }
    let second_level = parts[parts.len() - 2].as_str();
    let top_level = parts[parts.len() - 1].as_str();
    if second_level == "amazonaws"
        && top_level == "com"
        && parts[..parts.len() - 2]
            .iter()
            .any(|label| label == "s3" || label.starts_with("s3-"))
    {
        return parts.join(".");
    }
    let multi_tenant_suffix = matches!(
        (second_level, top_level),
        ("cloudfront", "net")
            | ("amazonaws", "com")
            | ("github", "io")
            | ("r2", "dev")
            | ("azureedge", "net")
            | ("pages", "dev")
            | ("workers", "dev")
            | ("vercel", "app")
            | ("netlify", "app")
    );
    let multipart_tld = top_level.len() == 2
        && matches!(
            second_level,
            "co" | "com" | "net" | "org" | "edu" | "gov" | "ac"
        );
    let keep = if (multi_tenant_suffix || multipart_tld) && parts.len() >= 3 {
        3
    } else {
        2
    };
    let start_label = parts.len() - keep;
    parts[start_label..].join(".")
}

fn refresh_same_site_or_host(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let left_domain = refresh_registrable_domain(left);
    let right_domain = refresh_registrable_domain(right);
    left_domain.contains('.') && left_domain == right_domain
}

fn refresh_is_compatible_stream_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "mkv"
            | "ts"
            | "m4s"
            | "m3u8"
            | "mpd"
            | "webm"
            | "mov"
            | "m4a"
            | "aac"
            | "mp3"
            | "flac"
    )
}

fn refresh_url_basename(url: &str) -> String {
    let without_query = url.trim().split(['?', '#']).next().unwrap_or("");
    let Some((_, rest)) = without_query.split_once("://") else {
        return String::new();
    };
    let Some((_, path)) = rest.split_once('/') else {
        return String::new();
    };
    path.rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("")
        .to_string()
}

fn refresh_specific_extension(filename: &str) -> Option<String> {
    let ext = Path::new(filename.trim())
        .extension()
        .and_then(|value| value.to_str())?
        .to_ascii_lowercase();
    if ext.is_empty()
        || matches!(
            ext.as_str(),
            "bin" | "dat" | "tmp" | "part" | "download" | "php" | "asp" | "aspx" | "jsp" | "cgi"
        )
    {
        None
    } else {
        Some(ext)
    }
}

fn refresh_is_generic_filename(filename: &str) -> bool {
    let stem = Path::new(filename.trim())
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "" | "download"
            | "file"
            | "index"
            | "master"
            | "playlist"
            | "manifest"
            | "stream"
            | "video"
    )
}

fn dual_track_part_complete(tmp_path: &Path, progress_path: &Path) -> bool {
    let Some(progress) = read_progress(progress_path) else {
        return false;
    };
    progress.status == "done"
        && progress.total > 0
        && progress.downloaded == progress.total
        && fs::metadata(tmp_path)
            .map(|meta| meta.len() == progress.total)
            .unwrap_or(false)
}

fn cleanup_dual_track_temp(
    video_tmp: &Path,
    audio_tmp: &Path,
    video_state_dir: &Path,
    audio_state_dir: &Path,
) {
    let _ = fs::remove_file(video_tmp);
    let _ = fs::remove_file(audio_tmp);
    let _ = fs::remove_dir_all(video_state_dir);
    let _ = fs::remove_dir_all(audio_state_dir);
}

fn run_dual_track_http_file(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: TaskSpec,
    replay_json: String,
) -> Result<(), String> {
    let audio_url = spec.audio_url.trim().to_string();
    if !crate::http_engine::remote_resource_url_allowed(&audio_url)
        || !crate::http_engine::http_fetch_url_allowed(&audio_url)
    {
        return Err("音轨下载地址无效或不安全".into());
    }
    {
        let allowed_hosts = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?
            .store()
            .setting_string("allowed_hosts", "")?;
        if !crate::net_policy::url_allowed(&audio_url, &allowed_hosts) {
            return Err("音轨下载地址不在允许的域名范围内".into());
        }
    }

    let (mut base_job, paths) = build_job(task_id, &spec)?;
    base_job.replay_json = replay_json;
    let temporary_body = materialize_replay_request_body(&base_job.replay_json, &paths)?;
    if let Some(path) = &temporary_body.0 {
        base_job.body_path = path.clone();
    }
    if is_bilibili_cdn_host(&spec.url)
        && !spec.source_page_url.trim().is_empty()
        && header_value_allowed("Referer", spec.source_page_url.trim())
        && !base_job
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("referer"))
    {
        base_job
            .headers
            .insert("Referer".into(), spec.source_page_url.trim().to_string());
    }
    if let Ok(mb) = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .store()
        .setting_u64("http_chunk_size_mb", 8)
    {
        base_job.chunk_bytes = mb.clamp(1, 64) * 1024 * 1024;
    }

    let task_dir = paths.task_dir().to_path_buf();
    let video_tmp = task_dir.join("video.part.m4s");
    let audio_tmp = task_dir.join("audio.part.m4s");
    let video_state_dir = task_dir.join("video_state");
    let audio_state_dir = task_dir.join("audio_state");
    fs::create_dir_all(&video_state_dir)
        .map_err(|error| format!("create video state directory: {error}"))?;
    fs::create_dir_all(&audio_state_dir)
        .map_err(|error| format!("create audio state directory: {error}"))?;
    let video_progress = video_state_dir.join("progress.json");
    let audio_progress = audio_state_dir.join("progress.json");
    let merged_mp4 = task_dir.join("merged.mp4");

    let total_conns = base_job.connections.max(1);
    let video_conns = if total_conns <= 1 {
        1
    } else {
        (total_conns * 3).div_ceil(4).max(1)
    };
    let audio_conns = if total_conns <= 1 {
        1
    } else {
        (total_conns / 4).max(1)
    };

    let sibling_abort = Arc::new(AtomicBool::new(false));
    let mut video_job = base_job.clone();
    video_job.output = video_tmp.clone();
    video_job.progress = video_progress.clone();
    video_job.total = 0;
    video_job.connections = video_conns;
    video_job.range_stop = Some(Arc::clone(&sibling_abort));

    let audio_headers = build_audio_track_headers(&spec, &video_job.headers, &audio_url);
    let audio_job = crate::http_engine::Job {
        url: audio_url.clone(),
        headers: audio_headers,
        output: audio_tmp.clone(),
        connections: audio_conns,
        chunk_bytes: video_job.chunk_bytes,
        total: 0,
        sequential: false,
        resume_from: 0,
        proxy: video_job.proxy.clone(),
        resource_key: crate::http_engine::canonical_url_key(&audio_url),
        etag: String::new(),
        last_modified: String::new(),
        control: paths.control.clone(),
        progress: audio_progress.clone(),
        method: "GET".into(),
        body_path: PathBuf::new(),
        mirrors: Vec::new(),
        replay_json: video_job.replay_json.clone(),
        curl_body_limit: None,
        range_stop: Some(Arc::clone(&sibling_abort)),
        installer_download: false,
        origin_boundary: spec.origin_boundary.clone(),
    };

    #[derive(Clone, Copy)]
    enum DualTrackKind {
        Video,
        Audio,
    }

    let (sender, receiver) = mpsc::channel();
    let (initial_bytes, _) = current_progress(&core, task_id);
    let mut rate = crate::http_engine::TransferRate::new(initial_bytes);
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();

    let mut video_finished = dual_track_part_complete(&video_tmp, &video_progress);
    let mut audio_finished = dual_track_part_complete(&audio_tmp, &audio_progress);
    let mut video_mirrors = Vec::new();

    let video_worker = (!video_finished).then(|| {
        let video_sender = sender.clone();
        let video_throttle = throttle.clone();
        let video_policy = net_policy.clone();
        thread::spawn(move || {
            let res = crate::net_policy::with_network_policy(video_policy, || {
                crate::net_policy::with_throttle_context(video_throttle, || {
                    run_job_report(&video_job)
                })
            });
            let _ = video_sender.send((DualTrackKind::Video, res));
        })
    });

    let audio_worker = (!audio_finished).then(|| {
        let audio_sender = sender.clone();
        thread::spawn(move || {
            let res = crate::net_policy::with_network_policy(net_policy, || {
                crate::net_policy::with_throttle_context(throttle, || run_job_report(&audio_job))
            });
            let _ = audio_sender.send((DualTrackKind::Audio, res));
        })
    });
    drop(sender);

    let download_result: Result<(), String> = (|| {
        while !video_finished || !audio_finished {
            match receiver.recv_timeout(Duration::from_millis(200)) {
                Ok((kind, outcome)) => {
                    let report = outcome.map_err(|error| match error {
                        crate::http_engine::EngineError::RangeUnsupported(message)
                            if !message.starts_with("resource identity changed:") =>
                        {
                            format!("range response rejected: {message}")
                        }
                        error => error.to_string(),
                    })?;
                    match kind {
                        DualTrackKind::Video => {
                            video_finished = true;
                            video_mirrors = report.mirrors;
                        }
                        DualTrackKind::Audio => {
                            audio_finished = true;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let vp = read_progress(&video_progress);
                    let ap = read_progress(&audio_progress);
                    let v_done = if video_finished {
                        fs::metadata(&video_tmp).map(|m| m.len()).unwrap_or(0)
                    } else {
                        vp.as_ref().map_or(0, |p| p.downloaded)
                    };
                    let a_done = if audio_finished {
                        fs::metadata(&audio_tmp).map(|m| m.len()).unwrap_or(0)
                    } else {
                        ap.as_ref().map_or(0, |p| p.downloaded)
                    };
                    let v_total = if video_finished {
                        v_done
                    } else {
                        vp.as_ref().map_or(0, |p| p.total)
                    };
                    let a_total = if audio_finished {
                        a_done
                    } else {
                        ap.as_ref().map_or(0, |p| p.total)
                    };
                    let downloaded = v_done.saturating_add(a_done);
                    let total =
                        (v_total > 0 && a_total > 0).then(|| v_total.saturating_add(a_total));
                    post_progress_speed(
                        &core,
                        task_id,
                        downloaded,
                        total,
                        rate.sample(downloaded),
                        "transfer",
                        "downloading",
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("dual-track HTTP worker disconnected".into());
                }
            }
        }
        Ok(())
    })();

    let user_canceled_before_join = matches!(
        crate::http_engine::read_control(&paths.control),
        crate::http_engine::Control::Cancel
    );
    if download_result.is_err() {
        // Interrupt the sibling worker via the private `sibling_abort` flag without
        // polluting `paths.control` with `"cancel"`, preserving completed/partial
        // track payloads and checkpoints for URL refresh or retry.
        sibling_abort.store(true, Ordering::SeqCst);
    }
    let video_joined = video_worker.map(thread::JoinHandle::join);
    let audio_joined = audio_worker.map(thread::JoinHandle::join);

    if let Err(error) = download_result {
        let control_after_join = crate::http_engine::read_control(&paths.control);
        let user_canceled = user_canceled_before_join
            || matches!(control_after_join, crate::http_engine::Control::Cancel);
        if user_canceled {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
            return Err("canceled".into());
        }
        if matches!(control_after_join, crate::http_engine::Control::Pause) || error == "paused" {
            return Err("paused".into());
        }
        return Err(error);
    }
    if let Some(joined) = video_joined {
        joined.map_err(|_| "dual-track video HTTP worker panicked".to_string())?;
    }
    if let Some(joined) = audio_joined {
        joined.map_err(|_| "dual-track audio HTTP worker panicked".to_string())?;
    }

    if !video_mirrors.is_empty() {
        core.lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?
            .set_mirror_result(
                task_id,
                video_mirrors
                    .into_iter()
                    .map(|item| MirrorStatus {
                        url: item.url,
                        final_url: item.final_url,
                        state: item.state,
                        detail: item.detail,
                        ranges: item.ranges,
                    })
                    .collect(),
            )?;
    }

    if let Err(error) = ensure_publish_allowed(&paths.control) {
        if error == "canceled" {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
        }
        return Err(error);
    }

    let combined_bytes = fs::metadata(&video_tmp)
        .map(|meta| meta.len())
        .unwrap_or(0)
        .saturating_add(fs::metadata(&audio_tmp).map(|meta| meta.len()).unwrap_or(0));
    mark_progress(
        &core,
        task_id,
        combined_bytes,
        (combined_bytes > 0).then_some(combined_bytes),
        "merging",
        "merging",
    )?;

    if let Err(error) = crate::media::mux_av_with_offset(
        &video_tmp,
        Some(&audio_tmp),
        &[],
        &merged_mp4,
        &paths.control,
        0.0,
    ) {
        let control_after_mux = crate::http_engine::read_control(&paths.control);
        if matches!(control_after_mux, crate::http_engine::Control::Cancel) {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
            return Err("canceled".into());
        }
        if matches!(control_after_mux, crate::http_engine::Control::Pause) || error == "paused" {
            let _ = fs::remove_file(&merged_mp4);
            return Err("paused".into());
        }
        return Err(error);
    }

    let mut publish_spec = spec;
    publish_spec.expected_size = None;
    let publish_res = complete_payload(&core, task_id, &paths, &merged_mp4, &publish_spec);
    match &publish_res {
        Ok(()) => {
            let keep_temp = core
                .lock()
                .ok()
                .and_then(|guard| guard.store().setting_bool("keep_temp_files", false).ok())
                .unwrap_or(false);
            if !keep_temp {
                cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
                if paths.final_output != merged_mp4 {
                    let _ = fs::remove_file(&merged_mp4);
                }
            }
        }
        Err(_)
            if matches!(
                crate::http_engine::read_control(&paths.control),
                crate::http_engine::Control::Cancel
            ) =>
        {
            cleanup_dual_track_temp(&video_tmp, &audio_tmp, &video_state_dir, &audio_state_dir);
            let _ = fs::remove_file(&merged_mp4);
        }
        Err(_) => {}
    }
    publish_res
}

fn run_http_file(
    core: Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: TaskSpec,
    replay_json: String,
) -> Result<(), String> {
    if !spec.audio_url.trim().is_empty() {
        return run_dual_track_http_file(core, task_id, spec, replay_json);
    }
    let (mut job, mut paths) = build_job(task_id, &spec)?;
    // A disconnected open FLV has no resumable identity. Preserve any recorded
    // media prefix on retry or recovery instead of opening the same path for truncation.
    if paths.output.is_file()
        && read_progress(&paths.progress)
            .is_some_and(|p| matches!(p.status.as_str(), "recording" | "recorded"))
    {
        match crate::http_engine::finish_flv_file(&paths.output) {
            Ok(_) => return complete_payload(&core, task_id, &paths, &paths.output, &spec),
            Err(crate::http_engine::EngineError::Failed(message))
                if message == crate::http_engine::FLV_NO_COMPLETE_MEDIA_TAGS
                    && crate::task_control::read_word(&paths.control) != "finish" =>
            {
                // Disconnected after header/metadata before any complete A/V tag arrived;
                // allow retry to reconnect cleanly instead of failing permanently.
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    job.replay_json = replay_json;
    let temporary_body = materialize_replay_request_body(&job.replay_json, &paths)?;
    if let Some(path) = &temporary_body.0 {
        job.body_path = path.clone();
    }
    if let Ok(mb) = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .store()
        .setting_u64("http_chunk_size_mb", 8)
    {
        job.chunk_bytes = mb.clamp(1, 64) * 1024 * 1024;
    }
    let (sender, receiver) = mpsc::channel();
    let (initial_bytes, _) = current_progress(&core, task_id);
    let mut rate = crate::http_engine::TransferRate::new(initial_bytes);
    let worker_abort = Arc::new(AtomicBool::new(false));
    let mut worker_job = job.clone();
    worker_job.range_stop = Some(Arc::clone(&worker_abort));
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();
    let allow_stream_recording =
        spec.expected_size.is_none() && spec.checksum.is_none() && spec.mirrors.is_empty();
    let worker = thread::spawn(move || {
        let result = crate::net_policy::with_network_policy(net_policy, || {
            crate::net_policy::with_throttle_context(throttle, || {
                crate::http_engine::run_file_job_report(&worker_job, allow_stream_recording)
            })
        });
        let _ = sender.send(result);
    });
    let mut worker_finished = false;
    let result = (|| loop {
        let result = receiver.recv_timeout(Duration::from_millis(200));
        if spec.filename.trim().is_empty() {
            if let Some(filename) = http_response_filename(&paths) {
                paths.final_output = paths.final_output.with_file_name(&filename);
                core.lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?
                    .set_task_filename(task_id, filename)?;
            }
        }
        match result {
            Ok(result) => {
                worker_finished = true;
                let report = result.map_err(|error| match error {
                    crate::http_engine::EngineError::RangeUnsupported(message)
                        if !message.starts_with("resource identity changed:") =>
                    {
                        format!("range response rejected: {message}")
                    }
                    error => error.to_string(),
                })?;
                if !report.mirrors.is_empty() {
                    core.lock()
                        .map_err(|_| "v7 Core mutex poisoned".to_string())?
                        .set_mirror_result(
                            task_id,
                            report
                                .mirrors
                                .into_iter()
                                .map(|item| MirrorStatus {
                                    url: item.url,
                                    final_url: item.final_url,
                                    state: item.state,
                                    detail: item.detail,
                                    ranges: item.ranges,
                                })
                                .collect(),
                        )?;
                }
                return complete_payload(&core, task_id, &paths, &paths.output, &spec);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(progress) = read_progress(&paths.progress) {
                    let recording = progress.status == "recording";
                    if recording && crate::task_control::read_word(&paths.control) == "finish" {
                        worker_abort.store(true, Ordering::SeqCst);
                    }
                    post_progress_speed(
                        &core,
                        task_id,
                        progress.downloaded,
                        (progress.total > 0).then_some(progress.total),
                        rate.sample(progress.downloaded),
                        "transfer",
                        if recording {
                            "recording"
                        } else {
                            "downloading"
                        },
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("download HTTP worker disconnected".into())
            }
        }
    })();
    if !worker_finished && result.is_err() {
        // Abort the child HTTP worker (both multi-range and single-stream) while
        // recording that `"cancel"` came from internal failure teardown so `spawn()`
        // still classifies the outcome as `"failed"` rather than user-canceled.
        worker_abort.store(true, Ordering::SeqCst);
        if matches!(
            crate::http_engine::read_control(&paths.control),
            crate::http_engine::Control::Run
        ) {
            mark_internal_teardown_control(&paths.control);
            let _ = paths.set_control("cancel");
        }
    }
    let joined = worker.join();
    match (result, joined) {
        (Ok(()), Ok(())) => Ok(()),
        (_, Err(_)) => Err("download HTTP worker panicked".into()),
        (Err(error), Ok(())) => Err(error),
    }
}

fn http_response_filename(paths: &TaskPaths) -> Option<String> {
    let metadata: Value =
        serde_json::from_slice(&fs::read(paths.progress.with_extension("response.json")).ok()?)
            .ok()?;
    let filename =
        crate::output_path::disposition_filename(metadata.get("content_disposition")?.as_str()?);
    (!filename.is_empty()).then_some(filename)
}

fn materialize_replay_request_body(
    replay_json: &str,
    paths: &TaskPaths,
) -> Result<TemporaryRequestBody, String> {
    if replay_json.trim().is_empty() {
        return Ok(TemporaryRequestBody(None));
    }
    let value: Value =
        serde_json::from_str(replay_json).map_err(|error| format!("请求上下文损坏: {error}"))?;
    let Some(encoded) = value.get("request_body").and_then(Value::as_str) else {
        return Ok(TemporaryRequestBody(None));
    };
    let body = decode_base64_bounded(encoded, MAX_REPLAY_BODY_BYTES)?;
    let path = paths.task_dir().join("request-body.bin");
    fs::write(&path, body).map_err(|error| format!("写入临时请求体失败: {error}"))?;
    Ok(TemporaryRequestBody(Some(path)))
}

fn decode_base64_bounded(value: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    if value.len() > max_bytes.div_ceil(3) * 4 + 4 {
        return Err("POST 请求体超过 128 KiB 限制".into());
    }
    let mut output = Vec::with_capacity(value.len() / 4 * 3);
    let mut block = [0u8; 4];
    let mut count = 0usize;
    let mut padded = false;
    for byte in value.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        if padded {
            return Err("POST 请求体 Base64 格式无效".into());
        }
        block[count] = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return Err("POST 请求体 Base64 格式无效".into()),
        };
        count += 1;
        if count != 4 {
            continue;
        }
        if block[0] == 64 || block[1] == 64 || (block[2] == 64 && block[3] != 64) {
            return Err("POST 请求体 Base64 填充无效".into());
        }
        output.push((block[0] << 2) | (block[1] >> 4));
        if block[2] != 64 {
            output.push((block[1] << 4) | (block[2] >> 2));
        }
        if block[3] != 64 {
            output.push((block[2] << 6) | block[3]);
        }
        padded = block[2] == 64 || block[3] == 64;
        count = 0;
        if output.len() > max_bytes {
            return Err("POST 请求体超过 128 KiB 限制".into());
        }
    }
    if count != 0 {
        return Err("POST 请求体 Base64 长度无效".into());
    }
    Ok(output)
}

fn task_failure_from_error(
    error: &str,
    stage: &str,
    url: &str,
    attempt: u32,
    has_credential_ref: bool,
) -> crate::TaskFailure {
    let lower = error.to_ascii_lowercase();
    let http_status = extract_http_status(error);
    let (code, hint) = if lower.starts_with("av_scan_error:") {
        (
            "AV_SCAN_FAILED".into(),
            "安全扫描未能完成，文件未发布；请检查扫描器配置后重试".into(),
        )
    } else if lower.starts_with("av_threat:") {
        (
            "AV_THREAT".into(),
            "安全扫描发现风险，文件不会发布到最终目录".into(),
        )
    } else if lower.starts_with("range response rejected:") {
        (
            "RANGE_UNSUPPORTED".into(),
            "服务器未按请求返回有效的分段数据，无法安全续传。已下载的缓存会保留；请回到来源页面重新获取地址并新建任务，不要反复重试原任务".into(),
        )
    } else if let Some(status) = http_status {
        let hint = match status {
            401 if !has_credential_ref => "服务器要求登录：手工新建任务请在“请求”页填写 Cookie 或 Authorization 请求头；也可从已登录页面通过浏览器插件重新发送",
            401 => "服务器拒绝了当前凭据，请回到原网页刷新登录状态后重新发送，或更新任务的请求头/Cookie",
            403 => "访问凭据或短效签名可能已过期，请回到原网页刷新后重新发送资源",
            404 => "资源地址已失效或文件已被移动，请回到来源页面重新识别",
            408 | 425 | 429 => "服务器暂时限制请求，请降低并发并稍后重试",
            500..=599 => "服务器暂时不可用，请稍后重试或切换备用地址",
            _ => "服务器拒绝了下载请求，请检查资源地址和站点规则",
        };
        (format!("HTTP_{status}"), hint.to_string())
    } else if lower.starts_with("resource identity changed:") {
        (
            "RESOURCE_CHANGED".into(),
            "服务端文件内容已变化，已保存的片段不会与新内容拼接。请新建任务下载当前文件，原任务缓存已保留".into(),
        )
    } else if is_missing_ffmpeg_error(&lower) {
        (
            "MEDIA_MERGE_FAILED".into(),
            "未找到可用的 FFmpeg 可执行文件，请在设置中配置正确的 FFmpeg 路径后重试".into(),
        )
    } else if lower.starts_with("ffmpeg ") || lower.contains("local playlist missing for ffmpeg") {
        (
            "MEDIA_MERGE_FAILED".into(),
            "分片已保留，请查看合流日志；修正问题后重试可复用已下载的分片".into(),
        )
    } else if is_size_disagreement(&lower) {
        (
            "SIZE_MISMATCH".into(),
            "服务端文件内容已变化，请重新识别后再下载".into(),
        )
    } else if lower.contains("checksum") || lower.contains("校验") {
        (
            "CHECKSUM_FAILED".into(),
            "文件校验未通过，请重新下载或确认发布方提供的校验值".into(),
        )
    } else if lower.contains("av_threat") || lower.contains("virus") || lower.contains("病毒") {
        (
            "AV_THREAT".into(),
            "安全扫描发现风险，文件不会发布到最终目录".into(),
        )
    } else if lower.contains("no space")
        || lower.contains("disk full")
        || lower.contains("磁盘空间")
    {
        (
            "DISK_FULL".into(),
            "清理保存盘空间或更换下载目录后重试".into(),
        )
    } else if lower.contains("access denied")
        || lower.contains("permission denied")
        || lower.contains("拒绝访问")
    {
        (
            "OUTPUT_PERMISSION".into(),
            "更换到当前用户可写的下载目录后重试".into(),
        )
    } else if lower.contains("timed out") || lower.contains("timeout") || lower.contains("超时") {
        (
            "NETWORK_TIMEOUT".into(),
            "检查网络或代理设置，降低并发后重试".into(),
        )
    } else if is_drm_protection_error(&lower, error) {
        (
            "DRM_PROTECTED".into(),
            "该流媒体受 DRM 加密保护，当前不支持直接解密下载".into(),
        )
    } else if is_network_policy_error(&lower, error) {
        (
            "NETWORK_POLICY".into(),
            "当前网络策略、域名白名单或代理配置拒绝了该请求，请检查设置后重试".into(),
        )
    } else if lower.contains("invalid url")
        || lower.contains("invalid uri")
        || lower.contains("地址无效")
    {
        (
            "INVALID_URL".into(),
            "检查下载地址格式，或回到来源页面重新识别".into(),
        )
    } else {
        (
            "DOWNLOAD_FAILED".into(),
            "查看任务日志确认失败位置，修正网络或站点设置后重试".into(),
        )
    };
    crate::TaskFailure {
        code,
        message: error.trim().chars().take(800).collect(),
        stage: stage.to_string(),
        url: url.to_string(),
        hint,
        http_status,
        attempt,
    }
}

fn is_drm_protection_error(lower: &str, raw: &str) -> bool {
    lower.contains("drm")
        || lower.contains("widevine")
        || lower.contains("playready")
        || lower.contains("fairplay")
        || lower.contains("clearkey")
        || lower.contains("wiseplay")
        || lower.contains("sample-aes")
        || lower.contains("keyformat")
        || raw.contains("加密保护")
        || raw.contains("不支持的 HLS 加密")
}

fn is_missing_ffmpeg_error(lower: &str) -> bool {
    lower.contains("ffmpeg not found")
        || lower.contains("missing ffmpeg")
        || lower.contains("ffmpeg 可执行文件")
}

fn is_network_policy_error(lower: &str, raw: &str) -> bool {
    raw.contains("允许的域名")
        || raw.contains("白名单")
        || raw.contains("未配置代理")
        || raw.contains("不支持的代理协议")
        || raw.contains("不支持 HTTPS 系统代理")
        || raw.contains("不支持的系统代理协议")
        || raw.contains("尚不支持到 HTTPS 代理")
        || raw.contains("代理地址无效")
        || raw.contains("代理主机无效")
        || raw.contains("代理认证失败")
        || raw.contains("拒绝认证方式")
        || raw.contains("系统代理解析失败")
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
}

fn is_auto_retryable_task_failure(failure_code: &str, error: &str) -> bool {
    let code_upper = failure_code.trim().to_ascii_uppercase();
    if matches!(
        code_upper.as_str(),
        "DISK_FULL"
            | "OUTPUT_PERMISSION"
            | "RANGE_UNSUPPORTED"
            | "RESOURCE_CHANGED"
            | "MEDIA_MERGE_FAILED"
            | "FFMPEG_MISSING"
            | "AV_THREAT"
            | "AV_SCAN_FAILED"
            | "INVALID_URL"
            | "DRM_PROTECTED"
            | "NETWORK_POLICY"
            | "POLICY_BLOCKED"
    ) {
        return false;
    }
    if let Some(raw_status) = code_upper.strip_prefix("HTTP_") {
        if let Ok(status) = raw_status.parse::<u16>() {
            if !crate::http_engine::retryable_http_status(status) {
                return false;
            }
        }
    }
    let lower = error.to_ascii_lowercase();
    if lower.starts_with("av_scan_error:")
        || lower.starts_with("resource identity changed:")
        || lower.starts_with("range response rejected:")
        || lower.starts_with("ffmpeg ")
        || lower.contains("local playlist missing for ffmpeg")
        || is_drm_protection_error(&lower, error)
        || is_missing_ffmpeg_error(&lower)
        || is_network_policy_error(&lower, error)
    {
        return false;
    }
    extract_http_status(error).is_none_or(crate::http_engine::retryable_http_status)
}

/// Every transport words a size disagreement differently, so the classifier has
/// to recognise all of them.  Matching only the literal "size mismatch" silently
/// dropped HTTP body/range, SFTP and web-seed failures into the generic hint,
/// which told the user to re-check the URL instead of telling them the resource
/// itself had changed.
fn is_size_disagreement(lower: &str) -> bool {
    lower.contains("size mismatch")
        || lower.contains("length mismatch")
        || lower.contains("大小不匹配")
        || lower.contains("长度不匹配")
}
fn failure_stage(current: &str, error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.starts_with("av_scan_error:") || lower.starts_with("av_threat:") {
        "av_scan".into()
    } else if lower.starts_with("ffmpeg ")
        || is_missing_ffmpeg_error(&lower)
        || lower.contains("local playlist missing for ffmpeg")
    {
        "merging".into()
    } else if lower.contains("checksum") || lower.contains("校验") {
        "checksum".into()
    } else if is_size_disagreement(&lower) {
        "size".into()
    } else if lower.contains("av_threat") || lower.contains("virus") || lower.contains("病毒") {
        "av_scan".into()
    } else if current.trim().is_empty() || current == "finished" {
        "transfer".into()
    } else {
        current.to_string()
    }
}

fn mark_progress(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    downloaded: u64,
    total: Option<u64>,
    stage: &str,
    status: &str,
) -> Result<(), String> {
    mark_progress_speed(core, task_id, downloaded, total, 0, stage, status)
}

fn mark_progress_speed(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    downloaded: u64,
    total: Option<u64>,
    speed_bytes_per_sec: u64,
    stage: &str,
    status: &str,
) -> Result<(), String> {
    // 文件事实在取锁前采集，锁内的 progress_event 只读内存。
    crate::progress_facts::refresh(crate::progress_facts::core_key(core), task_id);
    let mut guard = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    // 同步状态变化前先应用中继里排队的周期进度（同一把 Core 锁内），事件顺序与逐次同步写一致；
    // 已持锁，顺带应用其他任务的排队样本。
    crate::progress_relay::flush_task_locked(core, &mut guard, task_id);
    crate::progress_relay::drain_locked(core, &mut guard);
    guard.handle(CoreCommand::UpdateProgress {
        task_id: task_id.into(),
        downloaded_bytes: downloaded,
        total_bytes: total,
        speed_bytes_per_sec,
        stage: stage.into(),
        status: status.into(),
    })?;
    Ok(())
}

/// 周期进度：交给进度中继合并，worker 线程不阻塞等待全局 Core 锁（见 `progress_relay`）。
fn post_progress_speed(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    downloaded: u64,
    total: Option<u64>,
    speed_bytes_per_sec: u64,
    stage: &str,
    status: &str,
) {
    crate::progress_facts::refresh(crate::progress_facts::core_key(core), task_id);
    crate::progress_relay::post(
        core,
        task_id,
        crate::progress_relay::ProgressSample {
            downloaded,
            total,
            speed: speed_bytes_per_sec,
            stage: stage.into(),
            status: status.into(),
        },
    );
}

fn output_policy(core: &Arc<Mutex<PersistentCore>>) -> (String, bool) {
    let Ok(guard) = core.lock() else {
        return ("rename".into(), false);
    };
    (
        guard
            .store()
            .setting_string("existing_file_policy", "rename")
            .unwrap_or_else(|_| "rename".into()),
        guard
            .store()
            .setting_bool("keep_temp_files", false)
            .unwrap_or(false),
    )
}

fn scan_payloads(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    payloads: &[PathBuf],
    actual: u64,
) -> Result<(), String> {
    let (enabled, template, fail_on_threat) = {
        let guard = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
        let store = guard.store();
        (
            store.setting_bool("av_scan_enabled", false)?,
            store.setting_string("av_scan_command", "")?,
            store.setting_bool("av_scan_fail_on_threat", true)?,
        )
    };
    if !enabled {
        return Ok(());
    }
    mark_progress(core, task_id, actual, Some(actual), "av_scan", "checking")?;
    let mut threat_seen = false;
    for payload in payloads {
        ensure_publish_allowed(&paths.control)?;
        let result = crate::av_scan::scan_file(payload, &template);
        // A later clean file must not hide a threat the user chose to allow.
        if !threat_seen || result.state == "error" {
            core.lock()
                .map_err(|_| "v7 Core mutex poisoned".to_string())?
                .set_av_scan_result(
                    task_id,
                    AvScanStatus {
                        state: result.state.clone(),
                        engine: result.engine.clone(),
                        detail: result.detail.clone(),
                    },
                )?;
        }
        // Scanner failure is unknown safety, independent of the threat policy.
        if result.state == "error" {
            return Err(format!("av_scan_error: {}", result.detail));
        }
        if result.state == "threat" && fail_on_threat {
            return Err(format!("av_threat: {}", result.detail));
        }
        threat_seen |= result.state == "threat";
    }
    Ok(())
}

fn complete_payload(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    payload: &Path,
    spec: &TaskSpec,
) -> Result<(), String> {
    ensure_publish_allowed(&paths.control)?;
    reject_html_media_payload(payload, spec)?;
    let actual = fs::metadata(payload)
        .map_err(|error| error.to_string())?
        .len();
    mark_progress(
        core,
        task_id,
        actual,
        spec.expected_size.or(Some(actual)),
        "checking",
        "checking",
    )?;
    if let Some(expected) = spec.expected_size {
        if actual != expected {
            mark_progress(core, task_id, actual, Some(expected), "size", "checking")?;
            return Err(format!("size mismatch: expected {expected}, got {actual}"));
        }
    }
    if let Some(checksum) = spec
        .checksum
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        match crate::checksum::verify_file_result(payload, checksum) {
            Ok(Some(result)) => {
                core.lock()
                    .map_err(|_| "v7 Core mutex poisoned".to_string())?
                    .set_checksum_result(
                        task_id,
                        result.algorithm,
                        result.actual.clone(),
                        result.verified,
                    )?;
                if !result.verified {
                    mark_progress(core, task_id, actual, Some(actual), "checksum", "checking")?;
                    return Err(format!(
                        "checksum mismatch: expected {}, got {}",
                        result.expected, result.actual
                    ));
                }
            }
            Ok(None) => {}
            Err(error) => {
                mark_progress(core, task_id, actual, Some(actual), "checksum", "checking")?;
                return Err(error);
            }
        }
    }
    scan_payloads(core, task_id, paths, &[payload.to_path_buf()], actual)?;
    let (policy, keep_temp) = output_policy(core);
    let policy = if spec.preserve_existing_output {
        "rename"
    } else {
        &policy
    };
    let download_subtitles = core
        .lock()
        .ok()
        .and_then(|guard| guard.store().setting_bool("download_subtitles", true).ok())
        .unwrap_or(true);
    // Everything from here on runs after the payload is already at its final
    // location, so a store or power-action failure in this tail must not turn a
    // finished download into a failed task: the caller would mark it failed and
    // re-queue it, downloading a file the user already has while the on-disk state
    // contradicts the reported status. finish_published_task logs instead.
    ensure_publish_allowed(&paths.control)?;
    let metadata = fs::read(paths.progress.with_extension("response.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    let destination = crate::output_path::typed_output_path(
        payload,
        &paths.final_output,
        metadata
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or(&spec.mime_type),
        metadata
            .get("content_disposition")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let published = crate::output_path::publish_file(payload, &destination, policy, keep_temp)?;
    remember_published(paths, &published);
    // Returns Ok by construction; the signature keeps the "must never fail" contract
    // visible and lets the regression test assert it directly.
    finish_published_task(
        core,
        task_id,
        paths,
        &published,
        None,
        spec,
        download_subtitles,
    )
}

fn reject_html_media_payload(payload: &Path, spec: &TaskSpec) -> Result<(), String> {
    let mime = spec.mime_type.to_ascii_lowercase();
    let extension = Path::new(&spec.filename)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !mime.starts_with("video/")
        && !mime.starts_with("audio/")
        && !matches!(
            extension.as_str(),
            "mp4"
                | "m4v"
                | "mkv"
                | "webm"
                | "mov"
                | "avi"
                | "ts"
                | "mp3"
                | "m4a"
                | "aac"
                | "ogg"
                | "opus"
                | "flac"
                | "wav"
        )
    {
        return Ok(());
    }
    // 登录页常以 HTTP 200 返回；只读文件头，不能把它作为媒体成品发布。
    let mut prefix = [0u8; 4096];
    let size = fs::File::open(payload)
        .and_then(|mut file| file.read(&mut prefix))
        .map_err(|error| format!("读取媒体文件头失败: {error}"))?;
    let text = String::from_utf8_lossy(&prefix[..size]);
    let text = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if [
        "<!doctype html",
        "<html",
        "<head",
        "<body",
        "<script",
        "<form",
    ]
    .iter()
    .any(|tag| text.starts_with(tag))
    {
        return Err(
            "服务器返回了 HTML 登录页或错误页，未保存为媒体；请登录原网页并重新识别链接后重试"
                .into(),
        );
    }
    Ok(())
}

/// Finishes a task whose payload is already published at `published`.
///
/// Every step is best effort and none of them is allowed to fail the task, for the
/// reasons spelled out at the call site. The Core mutex is deliberately not held
/// across the MOTW write or the subtitle copy: `publish_file` may already have
/// copied the whole payload (a different volume, or `keep_temp_files`), and every
/// other worker plus every IPC request takes this same mutex.
///
/// `total` is the size to report when the caller already knows it. The torrent
/// selection branch publishes a *directory*, so measuring it would report the
/// directory's own metadata instead of the bytes it just wrote.
fn finish_published_task(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    paths: &TaskPaths,
    published: &Path,
    total: Option<u64>,
    spec: &TaskSpec,
    download_subtitles: bool,
) -> Result<(), String> {
    let total = total.or_else(|| fs::metadata(published).ok().map(|meta| meta.len()));
    crate::motw::mark_downloaded_file(published, &spec.url);
    let mut keep_subtitles = false;
    if download_subtitles {
        if let Err(error) = copy_subtitle_sidecars(&paths.task_dir(), published) {
            keep_subtitles = true;
            let _ = writeln!(
                std::io::stderr(),
                "v7 task {task_id} subtitle copy failed: {error}"
            );
        }
    }
    // 与开始播放串行，避免播放器刚挂载分片就被收尾删除。
    let mut player_state = player_ui_state()
        .lock()
        .map_err(|_| "player session lock".to_string());
    let mut thumbnail_guard = None;
    let playback_released = match player_state.as_mut() {
        Ok(state) if state.active && state.task_id == task_id => {
            let result = crate::player_thumbnail::cancel_and_wait().and_then(|guard| {
                thumbnail_guard = Some(guard);
                shared_player().and_then(|player| {
                    player.finish_download(&published.to_string_lossy(), &state.title)
                })
            });
            if result.is_ok() {
                state.release_mount();
            }
            result
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error.clone()),
    };
    let mut recorded = false;
    crate::progress_facts::refresh(crate::progress_facts::core_key(core), task_id);
    // 先持久化实际成品路径；只有记录成功，才能删除 published.path 恢复信息。
    match core.lock() {
        Ok(mut guard) => {
            let saved = guard.set_output_path(task_id, published.to_string_lossy().into_owned());
            if let Err(error) = &saved {
                let _ = writeln!(
                    std::io::stderr(),
                    "v7 task {task_id} was published but recording its output path failed: {error}"
                );
            }
            let completed = guard.handle(CoreCommand::UpdateProgress {
                task_id: task_id.into(),
                downloaded_bytes: total.unwrap_or(0),
                total_bytes: total,
                speed_bytes_per_sec: 0,
                stage: "finished".into(),
                status: "completed".into(),
            });
            recorded = saved.is_ok() && completed.is_ok();
            if let Err(error) = completed {
                let _ = writeln!(
                    std::io::stderr(),
                    "v7 task {task_id} was published but publishing its completion failed: {error}"
                );
            }
        }
        Err(_) => {
            let _ = writeln!(
                std::io::stderr(),
                "v7 task {task_id} was published but the Core mutex was poisoned"
            );
        }
    }
    // 完成状态和成品路径在播放器锁内持久化；后续播放只能挂载成品。
    // 递归清理可能被慢盘或杀毒扫描拖住，不能继续占用所有播放控制共用的锁。
    drop(player_state);
    drop(thumbnail_guard);
    let keep_temp = core
        .lock()
        .ok()
        .and_then(|guard| guard.store().setting_bool("keep_temp_files", false).ok())
        .unwrap_or(true);
    if !keep_temp {
        let cleanup = playback_released.and_then(|_| {
            if !recorded {
                return Err("成品状态未能保存，保留缓存以便恢复".to_string());
            }
            #[cfg(test)]
            BEFORE_COMPLETED_CACHE_CLEANUP.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
            cleanup_completed_media(paths, published, keep_subtitles)?;
            if !keep_subtitles {
                cleanup_task_metadata(paths)?;
            }
            Ok(())
        });
        if let Err(error) = cleanup {
            let _ = writeln!(
                std::io::stderr(),
                "v7 task {task_id} cache cleanup failed: {error}"
            );
            if let Ok(mut guard) = core.lock() {
                let _ = guard.emit(CoreEvent::Toast {
                    level: "warning".into(),
                    message: format!(
                        "下载已完成，但缓存未完全清理：{error}。可用“清理已完成”重试。"
                    ),
                });
            }
        }
    }
    if let Err(error) = maybe_schedule_power(core, task_id, spec) {
        let _ = writeln!(
            std::io::stderr(),
            "v7 task {task_id} was published but its completion power action failed: {error}"
        );
    }
    Ok(())
}

fn is_link_metadata(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn cleanup_task_metadata(paths: &TaskPaths) -> Result<(), String> {
    let dir = paths.task_dir();
    // 删除前丢弃内存进度副本，任务结束注销时不能把已清理的进度文件写回来。
    crate::task_control::forget_progress_dir(&dir);
    let Some(parent) = dir.parent() else {
        return Ok(());
    };
    if !matches!(
        parent.file_name().and_then(|name| name.to_str()),
        Some(".hls-tasks")
    ) {
        return Ok(());
    }
    for name in [
        "control",
        "progress.json",
        "progress.json.tmp",
        "torrent-selection.json",
        "source.torrent",
        "published.path",
        "progress.response.json",
        "native-engine.active.json.tmp",
    ] {
        remove_task_artifact(&dir.join(name))?;
    }
    match fs::remove_dir(&dir) {
        Ok(()) => {
            let _ = fs::remove_dir(parent);
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    }
    Ok(())
}

fn remove_task_artifact(path: &Path) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    // 不遍历符号链接或 Windows junction，避免缓存路径被重定向到其他目录。
    if is_link_metadata(&metadata) {
        return Err(format!("拒绝清理重解析路径: {}", path.display()));
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
            remove_task_artifact(&entry.map_err(|error| error.to_string())?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
    .map_err(|error| format!("{}: {error}", path.display()))
}

fn validate_owned_task_directory(paths: &TaskPaths) -> Result<(), String> {
    let dir = paths.task_dir();
    let parent = dir.parent().ok_or("任务缓存目录没有父目录")?;
    if !matches!(
        parent.file_name().and_then(|name| name.to_str()),
        Some(".hls-tasks")
    ) {
        return Err("拒绝清理非任务缓存目录".into());
    }
    for path in [parent, dir.as_path()] {
        match fs::symlink_metadata(path) {
            Ok(meta) if is_link_metadata(&meta) => {
                return Err(format!("拒绝清理重解析路径: {}", path.display()))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

fn remove_owned_task_directory(paths: &TaskPaths, published: Option<&Path>) -> Result<(), String> {
    validate_owned_task_directory(paths)?;
    let dir = paths.task_dir();
    let parent = dir.parent().ok_or("任务缓存目录没有父目录")?;
    if published.is_some_and(|path| logical_canonical(path).starts_with(logical_canonical(&dir))) {
        return Err("成品位于任务缓存目录内，请先将成品移出后再删除任务".into());
    }
    crate::task_control::forget_progress_dir(&dir);
    remove_task_artifact(&dir)?;
    // 仅尝试移除空的任务容器；有其他任务时不会递归删除。
    let _ = fs::remove_dir(parent);
    Ok(())
}

fn cleanup_completed_media(
    paths: &TaskPaths,
    published: &Path,
    keep_subtitles: bool,
) -> Result<(), String> {
    let task_dir = paths.task_dir();
    for path in [Some(task_dir.as_path()), task_dir.parent()]
        .into_iter()
        .flatten()
    {
        match fs::symlink_metadata(path) {
            Ok(meta) if is_link_metadata(&meta) => {
                return Err(format!("拒绝清理重解析路径: {}", path.display()))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
    }
    let root = logical_canonical(&task_dir);
    let published = logical_canonical(published);
    // 成品不存在时不能销毁仅存的分片；即使成品被配置在工作目录内，也必须保留。
    if !published.exists() {
        return Err("published media is missing; retaining temporary files".into());
    }
    let entries = match fs::read_dir(&task_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    // 检查点与播放字节优先级的内存副本随文件一起清理。
    crate::range_cache::forget_dir(&task_dir);
    crate::media::preview::forget_byte_priority(&task_dir);
    let mut first_error = None;
    for entry in entries {
        let result = (|| -> Result<(), String> {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // 只删媒体引擎生成的内容；保留成品定位、进度统计和未知文件。
            let temporary = matches!(
                name.as_ref(),
                "segments"
                    | "audio"
                    | "subs"
                    | "live-subtitles"
                    | "payload.downloading"
                    | "merged.mp4"
                    | "merged.ts"
                    | "merged.remux.log"
                    | "muxed.mp4"
                    | "init.mp4"
                    | "local.m3u8"
                    | "preview.m3u8"
                    | "preview-video.m3u8"
                    | "playback-ready"
                    | "playback-priority"
                    | ".playback-priority.tmp"
                    | "playback-byte-priority"
                    | ".playback-byte-priority.tmp"
                    | "vod_segments.json"
                    | "dash_vod_segments.json"
                    | ".vod_segments.json.tmp"
                    | ".dash_vod_segments.json.tmp"
                    | "live_state.json"
                    | "live_dash_state.json"
                    | "live_subtitles.json"
                    | "source.torrent"
                    | "audio.control"
                    | "request-body.bin"
                    | "native-engine.ranges.json"
                    | "native-engine.active.json"
                    | "native-engine.ranges.json.tmp"
                    | "native-engine.active.json.tmp"
                    | "progress.response.json"
                    | "payload.progress.json"
                    | "payload.progress.response.json"
                    | "init.progress.json"
                    | "init.progress.response.json"
                    | "sftp-resume.json"
                    | "ffmpeg-merge.log"
                    | "muxed.ffmpeg.log"
                    | "merged.ffmpeg.log"
                    | "video.part.m4s"
                    | "audio.part.m4s"
                    | "video_state"
                    | "audio_state"
                    | ".local.m3u8.tmp"
                    | ".preview.m3u8.tmp"
                    | ".preview-video.m3u8.tmp"
                    | ".live_state.json.tmp"
                    | ".live_dash_state.json.tmp"
            ) || name
                .strip_prefix("seg-")
                .and_then(|name| name.split_once('.'))
                .is_some_and(|(index, suffix)| {
                    let digits = index
                        .strip_suffix("-init")
                        .or_else(|| index.strip_suffix("-period"))
                        .unwrap_or(index);
                    !digits.is_empty()
                        && digits.bytes().all(|ch| ch.is_ascii_digit())
                        && matches!(
                            suffix,
                            "m4s" | "mp4" | "progress.json" | "progress.response.json"
                        )
                })
                || (name.starts_with("torrent-selection.json.") && name.ends_with(".tmp"));
            if !temporary || (keep_subtitles && name == "subs") {
                return Ok(());
            }
            let path = entry.path();
            let canonical = logical_canonical(&path);
            if !canonical.starts_with(&root) {
                return Err(format!("拒绝清理任务目录外的路径: {}", path.display()));
            }
            if published.starts_with(&canonical) {
                return Ok(());
            }
            remove_task_artifact(&path)
        })();
        // 单个文件被占用时继续清理其它分片，不让一次失败保留整个视频的缓存。
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn ensure_publish_allowed(control: &Path) -> Result<(), String> {
    match crate::task_control::read_word(control).as_str() {
        "pause" => Err("paused".into()),
        "cancel" => Err("canceled".into()),
        _ => Ok(()),
    }
}

fn remember_published(paths: &TaskPaths, published: &Path) {
    let _ = fs::write(
        paths.task_dir().join("published.path"),
        published.to_string_lossy().as_bytes(),
    );
}

fn resolved_task_output(core: &PersistentCore, task_id: &str, paths: &TaskPaths) -> PathBuf {
    resolved_snapshot_output(core.snapshot(task_id), paths)
}

fn resolved_snapshot_output(task: Option<&crate::TaskSnapshot>, paths: &TaskPaths) -> PathBuf {
    // 清理线程可在快照读取期间删除 marker；一次读取失败后仍须使用已持久化的成品路径。
    let marker = fs::read_to_string(paths.task_dir().join("published.path"));
    if let Ok(text) = &marker {
        let candidate = PathBuf::from(text.trim());
        // 成品丢失时也保留原路径，不能改指向其他任务的同名文件。
        if published_path_allowed(&candidate, paths) {
            return candidate;
        }
    }
    if let Some(task) = task.filter(|task| matches!(task.status.as_str(), "completed" | "done")) {
        let saved = PathBuf::from(&task.output_path);
        if !task.output_path.is_empty() && published_path_allowed(&saved, paths) {
            return saved;
        }
    }
    if matches!(marker, Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        && paths.final_output.exists()
    {
        paths.final_output.clone()
    } else {
        paths.output.clone()
    }
}

fn enrich_task_snapshots(tasks: &mut [crate::TaskSnapshot], specs: &HashMap<String, TaskSpec>) {
    for task in tasks {
        let Some(spec) = specs.get(&task.task_id) else {
            continue;
        };
        let Ok(paths) = TaskPaths::for_task(&task.task_id, spec) else {
            continue;
        };
        task.output_path = resolved_snapshot_output(Some(task), &paths)
            .to_string_lossy()
            .into_owned();
        task.playback_ready = if matches!(task.status.as_str(), "completed" | "done") {
            let output = Path::new(&task.output_path);
            task.output_missing = !(output.is_file()
                || (spec.resource_kind == crate::ResourceKind::Torrent && output.is_dir()));
            task.available_actions = crate::core_runtime::legal_actions(task);
            output.is_file()
        } else {
            playable_task_playlist(&paths).is_some() || playable_http_total(&paths, spec).is_some()
        };
    }
}

fn published_path_allowed(candidate: &Path, paths: &TaskPaths) -> bool {
    let canon = logical_canonical(candidate);
    let mut roots = vec![logical_canonical(&paths.task_dir())];
    if let Some(parent) = paths.final_output.parent() {
        roots.push(logical_canonical(parent));
    }
    roots
        .iter()
        .any(|root| canon != *root && canon.starts_with(root))
}

fn copy_subtitle_sidecars(task_dir: &Path, published: &Path) -> Result<(), String> {
    let subs = task_dir.join("subs");
    let entries = match fs::read_dir(subs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let stem = published
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("download");
    let parent = published.parent().unwrap_or(Path::new("."));
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "vtt" | "srt" | "ass" | "ssa" | "ttml") {
            continue;
        }
        let lang = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("und");
        if lang.contains(['/', '\\', ':']) || lang.contains("..") {
            return Err(format!("invalid subtitle filename: {}", path.display()));
        }
        let dest = parent.join(format!("{stem}.{lang}.{ext}"));
        let parent_canon = logical_canonical(parent);
        let dest_canon = logical_canonical(&dest);
        if dest_canon != parent_canon && !dest_canon.starts_with(&parent_canon) {
            return Err(format!(
                "subtitle destination escapes output directory: {}",
                dest.display()
            ));
        }
        fs::copy(&path, &dest)
            .map_err(|error| format!("copy subtitle {}: {error}", path.display()))?;
    }
    Ok(())
}

fn maybe_schedule_power(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<(), String> {
    let (action, title) = if crate::power_action::is_armed(&spec.completion_action) {
        let title = if spec.filename.trim().is_empty() {
            spec.url.clone()
        } else {
            spec.filename.clone()
        };
        (spec.completion_action.clone(), title)
    } else {
        let guard = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
        let profiles = load_queue_profiles(guard.store())?;
        let current_queue_id = guard
            .snapshot(task_id)
            .map(|task| task.queue_id.as_str())
            .filter(|id| !id.trim().is_empty())
            .unwrap_or(&spec.queue_id);
        let disrupted = guard.batch_disrupted_for_queue(current_queue_id);
        let mut effective_spec;
        let spec_for_queue = if current_queue_id == spec.queue_id {
            spec
        } else {
            effective_spec = spec.clone();
            effective_spec.queue_id = current_queue_id.to_string();
            &effective_spec
        };
        let Some(decision) = queue_completion_decision_for_batch(
            &guard.tasks(),
            &profiles,
            spec_for_queue,
            disrupted,
        ) else {
            return Ok(());
        };
        decision
    };
    if crate::power_action::pending().is_some() {
        return Ok(());
    }
    crate::power_action::schedule_with_title(&action, &title, 30)?;
    let bridge = {
        let mut guard = core
            .lock()
            .map_err(|_| "v7 Core mutex poisoned".to_string())?;
        let bridge = guard.presenter_bridge();
        let has_ui_subscribers = bridge.has_ui_subscribers();
        let _ = guard.emit(CoreEvent::PowerActionPending {
            action,
            title,
            delay_seconds: 30,
        });
        if !has_ui_subscribers {
            bridge.mark_power_action_pending();
            Some(bridge)
        } else {
            None
        }
    };
    if let Some(bridge) = bridge {
        bridge.wake(crate::core_service::PresenterWakeMode::BackgroundToast);
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn queue_completion_decision(
    tasks: &[crate::TaskSnapshot],
    profiles: &[QueueProfile],
    spec: &TaskSpec,
) -> Option<(String, String)> {
    let profile = profiles
        .iter()
        .find(|profile| profile.id == spec.queue_id)?;
    (crate::power_action::is_armed(&profile.completion_action)
        && queue_is_successfully_drained(tasks, &profile.id))
    .then(|| {
        (
            profile.completion_action.clone(),
            format!("队列：{}", profile.name),
        )
    })
}

fn queue_completion_decision_for_batch(
    tasks: &[crate::TaskSnapshot],
    profiles: &[QueueProfile],
    spec: &TaskSpec,
    batch_disrupted: Option<&std::collections::BTreeSet<String>>,
) -> Option<(String, String)> {
    let profile = profiles
        .iter()
        .find(|profile| profile.id == spec.queue_id)?;
    (crate::power_action::is_armed(&profile.completion_action)
        && queue_is_successfully_drained_for_batch(tasks, &profile.id, batch_disrupted))
    .then(|| {
        (
            profile.completion_action.clone(),
            format!("队列：{}", profile.name),
        )
    })
}

/// Stateless queue drain check: requires at least one completed/done task and
/// no pending, active, failed, or canceled tasks in the queue. Manually paused
/// tasks (`status == "paused"`) do not block completion power actions.
#[cfg_attr(not(test), allow(dead_code))]
fn queue_is_successfully_drained(tasks: &[crate::TaskSnapshot], queue_id: &str) -> bool {
    let mut has_completed = false;
    for task in tasks.iter().filter(|task| task.queue_id == queue_id) {
        match task.status.as_str() {
            "completed" | "done" => has_completed = true,
            "paused" => {}
            _ => return false,
        }
    }
    has_completed
}

/// Batch-aware queue drain check used at runtime by `maybe_schedule_power`:
/// requires at least one completed/done task and zero active/queued tasks, and
/// blocks if any task in the current run (`batch_disrupted`) is still failed or
/// canceled. Historical unrelated `paused`, `failed`, or `canceled` tasks from
/// earlier runs do not silently block completion power actions.
fn queue_is_successfully_drained_for_batch(
    tasks: &[crate::TaskSnapshot],
    queue_id: &str,
    batch_disrupted: Option<&std::collections::BTreeSet<String>>,
) -> bool {
    let mut has_completed = false;
    for task in tasks.iter().filter(|task| task.queue_id == queue_id) {
        match task.status.as_str() {
            "completed" | "done" => has_completed = true,
            "paused" => {}
            "failed" | "canceled" | "cancelled" => {
                if batch_disrupted.is_some_and(|ids| ids.contains(&task.task_id)) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    has_completed
}

fn poll_media_progress<T, F>(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    progress: &Path,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let throttle = crate::net_policy::current_throttle_context();
    let net_policy = crate::net_policy::current_network_policy();
    thread::spawn(move || {
        let result = crate::net_policy::with_network_policy(net_policy, || {
            crate::net_policy::with_throttle_context(throttle, work)
        });
        let _ = sender.send(result);
    });
    let initial_bytes = core
        .lock()
        .ok()
        .and_then(|core| core.snapshot(task_id).map(|task| task.downloaded_bytes))
        .unwrap_or(0);
    let mut rate = crate::http_engine::TransferRate::new(initial_bytes);
    let mut last_downloaded = initial_bytes;
    loop {
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(item) = read_progress(progress) {
                    // 恢复时先枚举视频缓存再枚举音轨缓存，不能把未枚举完整的前缀当成进度倒退。
                    if item.downloaded < last_downloaded && item.status != "recording" {
                        continue;
                    }
                    last_downloaded = last_downloaded.max(item.downloaded);
                    let merging = item.status == "merging";
                    let speed = if merging {
                        0
                    } else {
                        rate.sample(last_downloaded)
                    };
                    post_progress_speed(
                        core,
                        task_id,
                        last_downloaded,
                        (item.total > 0).then_some(item.total),
                        speed,
                        if merging { "merging" } else { "transfer" },
                        if merging {
                            "merging"
                        } else if item.status == "recording" {
                            "recording"
                        } else {
                            "downloading"
                        },
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("v7 media worker disconnected".into());
            }
        }
    }
}

fn site_rule_proxy_for_url(raw_site_rules: &str, url: &str) -> String {
    let rules = crate::parse_site_rules(raw_site_rules);
    let Some(rule) = crate::site_rules::matching_rule(&rules, url) else {
        return String::new();
    };
    match rule.proxy_mode.as_str() {
        "direct" => crate::net_policy::DIRECT_PROXY_SENTINEL.into(),
        "system" => crate::net_policy::SYSTEM_PROXY_SENTINEL.into(),
        "manual" if !rule.proxy.trim().is_empty() => rule.proxy.trim().to_string(),
        "manual" => crate::net_policy::INVALID_MANUAL_PROXY.into(),
        _ if !rule.proxy.trim().is_empty() => rule.proxy.trim().to_string(),
        _ => String::new(),
    }
}

fn infer_uncollapsed_spec_proxy(
    url: &str,
    spec_proxy: &str,
    proxy_mode: &str,
    raw_proxy_url: &str,
    proxy_bypass: &str,
    raw_site_rules: &str,
) -> String {
    let rule_ep = site_rule_proxy_for_url(raw_site_rules, url);
    let trimmed = spec_proxy.trim();
    if trimmed.is_empty() {
        return rule_ep;
    }
    if !rule_ep.is_empty() && trimmed == rule_ep {
        return rule_ep;
    }
    if trimmed == crate::net_policy::DIRECT_PROXY_SENTINEL
        && crate::net_policy::url_bypassed(url, proxy_bypass)
    {
        return String::new();
    }
    if trimmed == crate::net_policy::SYSTEM_PROXY_SENTINEL
        && proxy_mode.trim().eq_ignore_ascii_case("system")
    {
        return String::new();
    }
    if proxy_mode.trim().eq_ignore_ascii_case("manual")
        && !raw_proxy_url.trim().is_empty()
        && trimmed == raw_proxy_url.trim()
    {
        return String::new();
    }
    trimmed.to_string()
}

pub(crate) fn network_policy_for_explicit(
    core: &Arc<Mutex<PersistentCore>>,
    explicit_spec_proxy: &str,
) -> Result<crate::net_policy::NetworkPolicyContext, String> {
    let guard = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    let allowed_hosts = guard.store().setting_string("allowed_hosts", "")?;
    let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
    let raw_proxy_url = guard.store().setting_string("proxy_url", "")?;
    let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
    let proxy_url = guard.store().hydrate_proxy(&raw_proxy_url)?;
    let spec_proxy = guard.store().hydrate_proxy(explicit_spec_proxy)?;
    Ok(crate::net_policy::NetworkPolicyContext {
        allowed_hosts,
        proxy_mode,
        proxy_url,
        proxy_bypass,
        spec_proxy,
    })
}

fn task_network_policy_context(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<crate::net_policy::NetworkPolicyContext, String> {
    let guard = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    let allowed_hosts = guard.store().setting_string("allowed_hosts", "")?;
    let proxy_mode = guard.store().setting_string("proxy_mode", "system")?;
    let raw_proxy_url = guard.store().setting_string("proxy_url", "")?;
    let proxy_bypass = guard.store().setting_string("proxy_bypass", "")?;
    let raw_site_rules = guard.store().setting_string("site_rules", "")?;
    let raw_spec_proxy = match guard.task_explicit_proxy(task_id)? {
        Some(stored) if !stored.trim().is_empty() => stored,
        Some(_) => site_rule_proxy_for_url(&raw_site_rules, &spec.url),
        None => infer_uncollapsed_spec_proxy(
            &spec.url,
            &spec.proxy,
            &proxy_mode,
            &raw_proxy_url,
            &proxy_bypass,
            &raw_site_rules,
        ),
    };
    let proxy_url = guard.store().hydrate_proxy(&raw_proxy_url)?;
    let spec_proxy = guard.store().hydrate_proxy(&raw_spec_proxy)?;
    Ok(crate::net_policy::NetworkPolicyContext {
        allowed_hosts,
        proxy_mode,
        proxy_url,
        proxy_bypass,
        spec_proxy,
    })
}

fn apply_site_rules_to_spec(
    core: &Arc<Mutex<PersistentCore>>,
    mut spec: TaskSpec,
) -> Result<TaskSpec, String> {
    let raw = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?
        .store()
        .setting_string("site_rules", "")?;
    if let Some(rule) = crate::site_rules::matching_rule(&crate::parse_site_rules(&raw), &spec.url)
    {
        if spec.speed_limit_kib == 0 && rule.speed_limit_kib > 0 {
            spec.speed_limit_kib = rule.speed_limit_kib;
        }
        if spec.concurrency == 0 && rule.concurrency > 0 {
            spec.concurrency = rule.concurrency;
        }
        if spec.proxy.trim().is_empty() {
            match rule.proxy_mode.as_str() {
                "direct" => spec.proxy = crate::net_policy::DIRECT_PROXY_SENTINEL.into(),
                "system" => spec.proxy = crate::net_policy::SYSTEM_PROXY_SENTINEL.into(),
                "manual" if !rule.proxy.trim().is_empty() => spec.proxy = rule.proxy.clone(),
                "manual" => spec.proxy = crate::net_policy::INVALID_MANUAL_PROXY.into(),
                _ if !rule.proxy.trim().is_empty() => spec.proxy = rule.proxy.clone(),
                _ => {}
            }
        }
        if !rule.download_dir.trim().is_empty() && spec.download_dir.trim().is_empty() {
            spec.download_dir = rule.download_dir.clone();
        }
        if !rule.user_agent.trim().is_empty()
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("user-agent"))
        {
            spec.headers
                .insert("User-Agent".into(), rule.user_agent.clone());
        }
        if !rule.referer.trim().is_empty()
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("referer"))
        {
            spec.headers.insert("Referer".into(), rule.referer.clone());
        }
        if !rule.origin.trim().is_empty()
            && !spec
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("origin"))
        {
            spec.headers.insert("Origin".into(), rule.origin.clone());
        }
        if spec.credential_ref.is_none() && !rule.credential_ref.trim().is_empty() {
            spec.credential_ref = Some(rule.credential_ref.clone());
        }
    }
    Ok(spec)
}

pub(crate) fn task_throttle_context(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<crate::net_policy::ThrottleContext, String> {
    // 路径解析可能 canonicalize 本地源文件，放在取 Core 锁之前。
    let control = TaskPaths::for_task(task_id, spec)?.control;
    let core = core
        .lock()
        .map_err(|_| "v7 Core mutex poisoned".to_string())?;
    let configured_global = core.store().setting_u64("download_speed_limit_kib", 0)?;
    let speed_limit_enabled = core
        .store()
        .setting_bool("download_speed_limit_enabled", configured_global > 0)?;
    let global =
        crate::net_policy::effective_global_speed_limit_kib(configured_global, speed_limit_enabled);
    let schedule_enabled = core
        .store()
        .setting_bool("download_speed_schedule_enabled", false)?;
    let schedule_start = core
        .store()
        .setting_string("download_speed_schedule_start", "22:00")?;
    let schedule_end = core
        .store()
        .setting_string("download_speed_schedule_end", "08:00")?;
    let schedule_limit_kib = core.store().setting_u64("download_speed_schedule_kib", 0)?;
    let profile = load_queue_profiles(core.store())?
        .into_iter()
        .find(|profile| profile.id == spec.queue_id)
        .ok_or_else(|| format!("任务所属队列不存在: {}", spec.queue_id))?;
    Ok(crate::net_policy::ThrottleContext {
        global_limit_kib: global,
        schedule_enabled,
        schedule_start,
        schedule_end,
        schedule_limit_kib,
        hourly_quota_mib: core.store().setting_u64("download_hourly_quota_mib", 0)?,
        queue_id: profile.id,
        queue_limit_kib: profile.speed_limit_kib,
        task_id: task_id.to_string(),
        task_limit_kib: u64::from(spec.speed_limit_kib),
        control,
    })
}

fn specs_from_metalink(
    text: &str,
    template: &TaskSpec,
    auto: bool,
    dirs: &crate::category::CategoryDirs,
) -> Result<Vec<TaskSpec>, String> {
    Ok(crate::parse_metalink(text)?
        .into_iter()
        .map(|file| {
            let mut spec = spec_from_url(template, &file.url, &file.name, auto, dirs, None);
            spec.mirrors = file.mirrors;
            spec.checksum = (!file.checksum.is_empty()).then_some(file.checksum);
            spec.expected_size = (file.size > 0).then_some(file.size);
            spec
        })
        .collect())
}

fn spec_from_url(
    template: &TaskSpec,
    url: &str,
    filename: &str,
    auto: bool,
    dirs: &crate::category::CategoryDirs,
    known_kind: Option<crate::ResourceKind>,
) -> TaskSpec {
    let mut spec = template.clone();
    let changed_url = url != template.url;
    spec.url = url.to_string();
    // 已识别的同一资源保留媒体类型；导入/采集出来的新 URL 才重新分类。
    if let Some(kind) = known_kind {
        spec.resource_kind = kind;
    } else if changed_url || spec.resource_kind == crate::ResourceKind::File {
        spec.resource_kind = if !changed_url && spec.request_method.eq_ignore_ascii_case("GET") {
            match spec
                .mime_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/mpegurl"
                | "audio/x-mpegurl" => crate::ResourceKind::Hls,
                "application/dash+xml" => crate::ResourceKind::Dash,
                _ => crate::classify_url(url),
            }
        } else {
            crate::classify_url(url)
        };
    }
    if changed_url {
        spec.resource_key = crate::http_engine::canonical_url_key(url);
        spec.etag.clear();
        spec.last_modified.clear();
        spec.expected_size = None;
        spec.checksum = None;
        spec.mirrors.clear();
        spec.audio_url.clear();
        spec.local_source_path = None;
    }
    if !filename.trim().is_empty() {
        spec.filename = filename.to_string();
    }
    spec.harvest = false;
    drop_cross_origin_task_secrets(&mut spec, &template.url, url);
    if spec.resource_kind != crate::ResourceKind::Torrent && spec.crawl_resource_key.is_empty() {
        spec.download_dir = crate::category::resolve_category_dir(
            &template.download_dir,
            &spec.filename,
            &spec.url,
            spec.resource_kind,
            auto,
            dirs,
        );
    }
    spec
}

fn drop_cross_origin_task_secrets(spec: &mut TaskSpec, from: &str, to: &str) {
    let from_origin = crate::credentials::request_origin(from);
    let to_origin = crate::credentials::request_origin(to);
    if !from_origin.is_empty() && !to_origin.is_empty() && from_origin == to_origin {
        return;
    }
    spec.headers.retain(|key, _| !sensitive_header_name(key));
    if is_bilibili_cdn_host(from)
        && is_bilibili_cdn_host(to)
        && !spec.source_page_url.trim().is_empty()
        && header_value_allowed("Referer", spec.source_page_url.trim())
        && !spec
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("referer"))
    {
        spec.headers
            .insert("Referer".into(), spec.source_page_url.trim().to_string());
    }
    spec.credential_ref = None;
    spec.replay_context_ref = None;
    spec.body_path.clear();
    spec.request_method = "GET".into();
}

fn seal_spec_secrets(coordinator: &CoreCoordinator, spec: TaskSpec) -> Result<TaskSpec, String> {
    seal_spec_secrets_with_explicit(coordinator, spec, &BTreeMap::new())
}

fn seal_spec_secrets_with_explicit(
    coordinator: &CoreCoordinator,
    mut spec: TaskSpec,
    explicit_headers: &BTreeMap<String, String>,
) -> Result<TaskSpec, String> {
    let sensitive_keys: Vec<String> = spec
        .headers
        .keys()
        .filter(|name| sensitive_header_name(name))
        .cloned()
        .collect();
    let explicit_non_sensitive: serde_json::Map<String, Value> = explicit_headers
        .keys()
        .filter(|name| !sensitive_header_name(name) && !name.eq_ignore_ascii_case("cookie"))
        .filter_map(|name| {
            spec.headers
                .iter()
                .find(|(current, _)| current.eq_ignore_ascii_case(name))
                .map(|(current, value)| (current.clone(), Value::String(value.clone())))
        })
        .collect();
    if sensitive_keys.is_empty()
        && (spec.credential_ref.is_none()
            || spec.credential_ref.as_deref() == Some(DEFAULT_COOKIE_CREDENTIAL_REF)
            || explicit_non_sensitive.is_empty())
    {
        return Ok(spec);
    }
    let mut protected_headers = serde_json::Map::new();
    for key in &sensitive_keys {
        if let Some(value) = spec.headers.remove(key) {
            protected_headers.insert(key.clone(), Value::String(value));
        }
    }
    let new_cookie = protected_headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("cookie"))
        .and_then(|(_, value)| value.as_str())
        .map(str::to_string);
    let mut context = if let Some(credential_ref) = spec.credential_ref.as_deref() {
        let is_default_cookie = credential_ref == DEFAULT_COOKIE_CREDENTIAL_REF;
        match coordinator.load_credential(credential_ref)? {
            None if is_default_cookie || sensitive_keys.is_empty() => {
                if sensitive_keys.is_empty() {
                    return Ok(spec);
                }
                serde_json::Map::new()
            }
            None => return Err("请求凭据不存在，请重新获取站点凭据".to_string()),
            Some(blob) if is_default_cookie && blob.trim().is_empty() => {
                if sensitive_keys.is_empty() {
                    return Ok(spec);
                }
                serde_json::Map::new()
            }
            Some(blob) => {
                let plain = CredentialVault
                    .unprotect(&blob)
                    .map_err(|_| "请求凭据无法解密，请重新获取站点凭据".to_string())?;
                if is_default_cookie && plain.trim().is_empty() {
                    if sensitive_keys.is_empty() {
                        return Ok(spec);
                    }
                    serde_json::Map::new()
                } else {
                    if sensitive_keys.is_empty() {
                        let mut simulated = spec.headers.clone();
                        let bound = crate::credentials::bind_replay_source_url(&plain, &spec.url);
                        apply_replay_json_for(&mut simulated, &bound, &spec.url);
                        let replay_clobbers_explicit =
                            explicit_non_sensitive.iter().any(|(key, expected)| {
                                let want = expected.as_str().unwrap_or("");
                                simulated
                                    .iter()
                                    .find(|(sim_key, _)| sim_key.eq_ignore_ascii_case(key))
                                    .map(|(_, sim_val)| sim_val.as_str())
                                    != Some(want)
                            });
                        if !replay_clobbers_explicit {
                            return Ok(spec);
                        }
                    }
                    serde_json::from_str::<serde_json::Map<String, Value>>(&plain)
                        .map_err(|_| "请求凭据上下文已损坏，请重新获取站点凭据".to_string())?
                }
            }
        }
    } else {
        serde_json::Map::new()
    };
    let mut existing_headers = match context.remove("request_headers") {
        Some(Value::Object(headers)) => headers,
        Some(Value::String(text)) => serde_json::from_str::<serde_json::Map<String, Value>>(&text)
            .map_err(|_| "请求凭据中的请求头已损坏，请重新获取站点凭据".to_string())?,
        None => serde_json::Map::new(),
        _ => return Err("请求凭据中的请求头已损坏，请重新获取站点凭据".into()),
    };
    let mut non_cookie_overrides: serde_json::Map<String, Value> = protected_headers
        .iter()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("cookie"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (key, value) in explicit_non_sensitive {
        non_cookie_overrides.insert(key, value);
    }
    if !protected_headers.is_empty() {
        crate::credentials::merge_protected_headers(&mut existing_headers, protected_headers);
    }
    if !existing_headers.is_empty() || !sensitive_keys.is_empty() {
        context.insert("request_headers".into(), Value::Object(existing_headers));
    }
    if !non_cookie_overrides.is_empty() {
        crate::credentials::overwrite_replay_headers(
            &mut context,
            &spec.url,
            &non_cookie_overrides,
        );
    }
    if let Some(cookie) = new_cookie {
        crate::credentials::overwrite_replay_cookie(&mut context, &spec.url, &cookie);
    }
    let json = Value::Object(context).to_string();
    let blob = if cfg!(windows) {
        CredentialVault.protect(&json)?
    } else {
        json
    };
    let credential_ref = format!("ui-{:x}-{:x}", simple_hash(&spec.url), simple_hash(&blob));
    coordinator.store_credential(&credential_ref, &blob, "browser_replay")?;
    spec.credential_ref = Some(credential_ref);
    Ok(spec)
}

pub(crate) fn sensitive_header_name(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    normalized == "cookie"
        || normalized == "authorization"
        || normalized == "proxy-authorization"
        || normalized.contains("token")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("api-key")
        || normalized.contains("apikey")
}

fn simple_hash(value: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn take_header(headers: &mut BTreeMap<String, String>, name: &str) -> Option<String> {
    let key = headers
        .keys()
        .find(|key| key.eq_ignore_ascii_case(name))
        .cloned()?;
    headers.remove(&key)
}

#[derive(Clone)]
struct PlayerUiState {
    active: bool,
    mount_token: String,
    session_generation: u64,
    layout_generation: u64,
    title: String,
    task_id: String,
    status: String,
    paused: bool,
    speed: f64,
}

impl Default for PlayerUiState {
    fn default() -> Self {
        Self {
            active: false,
            mount_token: String::new(),
            session_generation: 0,
            layout_generation: 0,
            title: String::new(),
            task_id: String::new(),
            status: "STOPPED".into(),
            paused: false,
            speed: 1.0,
        }
    }
}

impl PlayerUiState {
    fn release_mount(&mut self) {
        if !self.mount_token.is_empty() {
            if let Ok(server) = shared_local_media() {
                server.unmount(&self.mount_token);
            }
            self.mount_token.clear();
        }
    }
}

fn player_ui_state() -> &'static Mutex<PlayerUiState> {
    static STATE: OnceLock<Mutex<PlayerUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PlayerUiState::default()))
}

fn emit_player_session(
    coordinator: &CoreCoordinator,
    state: &PlayerUiState,
) -> Result<Vec<EventEnvelope>, String> {
    let metadata = shared_player()
        .map(|player| player.metadata())
        .unwrap_or_default();
    let paused = metadata.paused.unwrap_or(state.paused);
    let active = metadata.session_active.unwrap_or(state.active);
    let status = if !active {
        "STOPPED"
    } else if paused {
        "PAUSED"
    } else if state.status == "PAUSED" {
        "PLAYING"
    } else {
        &state.status
    };
    coordinator.lock()?.emit(CoreEvent::PlayerSession {
        active,
        session_generation: state.session_generation,
        layout_generation: state.layout_generation,
        title: state.title.clone(),
        task_id: state.task_id.clone(),
        status: status.into(),
        paused,
        speed: metadata.speed.unwrap_or(state.speed),
        position_seconds: metadata.position_seconds,
        duration_seconds: metadata.duration_seconds,
        position_available: metadata.position_available,
        audio_tracks: metadata.audio_tracks,
        subtitle_tracks: metadata.subtitle_tracks,
        volume: metadata.volume,
        muted: metadata.muted,
        buffered_end_seconds: metadata.buffered_end_seconds,
        buffering: metadata.buffering,
        tracks: metadata.tracks,
    })
}

fn play_task(coordinator: &CoreCoordinator, task_id: &str) -> Result<Vec<EventEnvelope>, String> {
    let mut current = player_ui_state()
        .lock()
        .map_err(|_| "player session lock")?;
    let _thumbnails = crate::player_thumbnail::cancel_and_wait()?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let server = shared_local_media()?;
    let url = mount_task_url(coordinator, task_id, server)?;
    let mount_token = media_token_from_url(&url).ok_or("播放地址缺少媒体标识")?;
    let title = crate::player::sanitize_title(if spec.title.trim().is_empty() {
        &spec.filename
    } else {
        &spec.title
    });
    if let Err(error) = shared_player()?.play(&url, &title) {
        server.unmount(&mount_token);
        return Err(error);
    }
    current.release_mount();
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    let state = PlayerUiState {
        active: true,
        mount_token,
        session_generation: GENERATION.fetch_add(1, Ordering::SeqCst) + 1,
        layout_generation: 0,
        title,
        task_id: task_id.to_string(),
        status: "PLAYING".into(),
        paused: false,
        speed: 1.0,
    };
    *current = state.clone();
    drop(current);
    emit_player_session(coordinator, &state)
}

fn stop_task_player(coordinator: &CoreCoordinator, task_id: &str) -> Result<(), String> {
    let mut state = player_ui_state()
        .lock()
        .map_err(|_| "player session lock")?;
    if state.active && state.task_id == task_id {
        let _thumbnails = crate::player_thumbnail::cancel_and_wait()?;
        shared_player()?.stop();
        state.release_mount();
        *state = PlayerUiState::default();
        emit_player_session(coordinator, &state)?;
    }
    Ok(())
}

pub(crate) fn playable_task_playlist(paths: &TaskPaths) -> Option<PathBuf> {
    // preview 清单只在连续分片及所需音轨均就绪时发布。
    let playlist = paths.task_dir().join("preview.m3u8");
    playlist.is_file().then_some(playlist)
}

pub(crate) fn playable_http_total(paths: &TaskPaths, spec: &TaskSpec) -> Option<u64> {
    if spec.resource_kind != crate::ResourceKind::File {
        return None;
    }
    let extension = paths
        .final_output
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "mp4"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "m4v"
            | "mp3"
            | "m4a"
            | "aac"
            | "flac"
            | "ogg"
            | "opus"
            | "wav"
            | "ts"
    ) {
        return None;
    }
    let checkpoint = crate::range_cache::load_in(&paths.task_dir())?;
    let total = checkpoint.total.filter(|total| *total > 0)?;
    if checkpoint.version != Some(2)
        || checkpoint.ranges.is_empty()
        || paths.output.metadata().ok()?.len() != total
    {
        return None;
    }
    Some(total)
}

fn mount_task_url(
    coordinator: &CoreCoordinator,
    task_id: &str,
    server: &crate::playback::MediaServer,
) -> Result<String, String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let token = crate::playback::random_mount_token();
    let (completed, published) = {
        let core = coordinator.lock()?;
        let completed = core
            .snapshot(task_id)
            .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"));
        (completed, resolved_task_output(&core, task_id, &paths))
    };
    let url = if completed {
        if !published.is_file() {
            return Err("下载成品不存在".into());
        }
        server.mount(&token, published);
        server.url_for(&token)
    } else if playable_task_playlist(&paths).is_some() {
        server.mount_downloading(&token, paths.task_dir());
        format!("{}/preview.m3u8", server.url_for(&token))
    } else if let Some(total) = playable_http_total(&paths, &spec) {
        crate::media::preview::request_byte_priority(&paths.task_dir(), 0)?;
        server.mount_growing(&token, paths.task_dir(), paths.output.clone(), total);
        server.url_for(&token)
    } else {
        return Err(if completed {
            "下载成品不存在"
        } else {
            "可播放的分片、音轨或文件字节范围尚未就绪；请稍候或等待下载完成"
        }
        .into());
    };
    Ok(url)
}

fn media_token_from_url(url: &str) -> Option<String> {
    url.split("/media/")
        .nth(1)
        .map(|rest| rest.split('/').next().unwrap_or(rest).to_string())
        .filter(|token| !token.is_empty())
}

#[derive(Clone, Default)]
struct CastMount {
    token: String,
    media_url: String,
    title: String,
    task_id: String,
}

fn active_cast_mount() -> &'static Mutex<Option<CastMount>> {
    static MOUNT: OnceLock<Mutex<Option<CastMount>>> = OnceLock::new();
    MOUNT.get_or_init(|| Mutex::new(None))
}

fn remember_cast_mount(token: &str, media_url: &str, title: &str, task_id: &str) {
    let previous = active_cast_mount().lock().ok().and_then(|mut current| {
        current.replace(CastMount {
            token: token.into(),
            media_url: media_url.into(),
            title: title.into(),
            task_id: task_id.into(),
        })
    });
    if let Some(previous) = previous.filter(|item| item.token != token) {
        if let Ok(server) = shared_media() {
            server.unmount(&previous.token);
        }
    }
}

fn clear_cast_mount() {
    let mount = active_cast_mount()
        .lock()
        .ok()
        .and_then(|mut current| current.take());
    if let Some(mount) = mount {
        if let Ok(server) = shared_media() {
            server.unmount(&mount.token);
        }
    }
}

fn cast_lan_host(device_id: &str) -> Result<String, String> {
    let address = if device_id.trim().is_empty() {
        crate::cast::preferred_lan_ipv4()
    } else {
        crate::cast::device_lan_ipv4(device_id)
    };
    address
        .map(|ip| ip.to_string())
        .ok_or_else(|| "无法确定到投屏设备的局域网出口地址".to_string())
}

fn cast_operation() -> &'static Mutex<()> {
    static OPERATION: OnceLock<Mutex<()>> = OnceLock::new();
    OPERATION.get_or_init(|| Mutex::new(()))
}

fn cast_control_events(
    coordinator: &CoreCoordinator,
    action: &str,
    generation: Option<u64>,
) -> Result<Vec<EventEnvelope>, String> {
    // Receiver I/O is serialized with source replacement, independently of
    // Core's state lock and of the local-player session.
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let current = crate::cast::session_generation();
    if generation.is_some_and(|expected| expected == 0 || expected != current) {
        return Err("投屏会话已经改变，请刷新后重试".into());
    }
    if action == "stop" {
        let fallback = crate::cast::last_session_status();
        let stop_result = crate::cast::control_session("stop");
        clear_cast_mount();
        let playback = match stop_result {
            Ok(playback) => playback,
            Err(_) => crate::cast::CastPlaybackStatus {
                label: fallback.label,
                device_kind: fallback.device_kind,
                state: "STOPPED".into(),
                ..Default::default()
            },
        };
        return coordinator.lock()?.emit(CoreEvent::CastSession {
            active: false,
            session_generation: current,
            title: String::new(),
            device: playback.label,
            status: "STOPPED".into(),
            task_id: String::new(),
            media_url: String::new(),
            device_kind: playback.device_kind,
            supported_actions: Vec::new(),
            playing: false,
            paused: false,
            position_seconds: 0,
            duration_seconds: 0,
            position_available: false,
        });
    }
    let playback = crate::cast::control_session(action)?;
    let mount = active_cast_mount()
        .lock()
        .map_err(|_| "投屏来源锁不可用")?
        .clone()
        .unwrap_or_default();
    coordinator.lock()?.emit(CoreEvent::CastSession {
        active: !playback.device_kind.is_empty(),
        session_generation: current,
        title: mount.title,
        device: playback.label,
        status: match action {
            "pause" => "已暂停投屏".into(),
            "play" => "继续投屏".into(),
            "status" => playback.state.clone(),
            "seek_back" => "已后退 10 秒".into(),
            "seek_forward" => "已快进 10 秒".into(),
            _ if action.starts_with("seek_to:") => "已跳转".into(),
            _ if action.starts_with("seek:") => "已调整播放位置".into(),
            _ => action.into(),
        },
        task_id: mount.task_id,
        media_url: mount.media_url,
        device_kind: playback.device_kind,
        supported_actions: playback.supported_actions,
        playing: playback.playing,
        paused: playback.paused,
        position_seconds: playback.position_seconds,
        duration_seconds: playback.duration_seconds,
        position_available: playback.position_available,
    })
}

fn cast_task(coordinator: &CoreCoordinator, task_id: &str) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let host = cast_lan_host("")?;
    let loopback = mount_task_url(coordinator, task_id, shared_media()?)?;
    let token = media_token_from_url(&loopback).ok_or_else(|| "播放地址无效".to_string())?;
    let server = shared_media()?;
    server.enable_lan();
    let location = crate::cast::lan_media_url(server, &token, &host)?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let title = crate::player::sanitize_title(if spec.title.trim().is_empty() {
        &spec.filename
    } else {
        &spec.title
    });
    let _ = crate::cast::ssdp_notify(&location);
    crate::cast::remember_lan_share("局域网播放地址");
    remember_cast_mount(&token, &location, &title, task_id);
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title,
        device: "局域网".into(),
        status: "已在局域网发布播放地址".into(),
        task_id: task_id.to_string(),
        media_url: location,
        device_kind: "lan".into(),
        supported_actions: vec!["stop".into()],
        playing: false,
        paused: false,
        position_seconds: 0,
        duration_seconds: 0,
        position_available: false,
    })
}

fn cast_to_device(
    coordinator: &CoreCoordinator,
    task_id: &str,
    device_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let host = cast_lan_host(device_id)?;
    let loopback = mount_task_url(coordinator, task_id, shared_media()?)?;
    let token = media_token_from_url(&loopback).ok_or_else(|| "播放地址无效".to_string())?;
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let server = shared_media()?;
    server.enable_lan();
    let location = crate::cast::lan_media_url(server, &token, &host)?;
    let title = if spec.title.is_empty() {
        spec.filename.clone()
    } else {
        spec.title
    };
    if device_id.trim().is_empty() {
        let _ = crate::cast::ssdp_notify(&location);
        crate::cast::remember_lan_share("局域网播放地址");
        remember_cast_mount(&token, &location, &title, task_id);
        return coordinator.lock()?.emit(CoreEvent::CastSession {
            session_generation: crate::cast::session_generation(),
            active: true,
            title,
            device: "局域网".into(),
            status: "已发出局域网投屏通知".into(),
            task_id: task_id.to_string(),
            media_url: location,
            device_kind: "lan".into(),
            supported_actions: vec!["stop".into()],
            playing: false,
            paused: false,
            position_seconds: 0,
            duration_seconds: 0,
            position_available: false,
        });
    }
    let device = match crate::cast::play_on_device(device_id, &location, &title) {
        Ok(device) => device,
        Err(error) => {
            server.unmount(&token);
            return Err(error);
        }
    };
    let playback = crate::cast::last_session_status();
    remember_cast_mount(&token, &location, &title, task_id);
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title,
        device,
        status: "正在投屏".into(),
        task_id: task_id.to_string(),
        media_url: location,
        device_kind: playback.device_kind,
        supported_actions: playback.supported_actions,
        playing: playback.playing,
        paused: playback.paused,
        position_seconds: playback.position_seconds,
        duration_seconds: playback.duration_seconds,
        position_available: playback.position_available,
    })
}

fn share_media(
    coordinator: &CoreCoordinator,
    path: &str,
    url: &str,
    title: &str,
    device_id: &str,
    request_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let path = path.trim();
    let url = url.trim();
    if path.is_empty() == url.is_empty() {
        return Err("请选择一个本机媒体文件或媒体链接".into());
    }
    let browser_request = if request_id.is_empty() {
        None
    } else {
        let request = coordinator
            .query_handoffs(Some(request_id), None, false)?
            .into_iter()
            .filter_map(|item| serde_json::from_str::<MediaPushRequest>(&item).ok())
            .find(|item| item.id == request_id && item.status == "pending")
            .ok_or("浏览器投送请求已结束或不存在")?;
        if !path.is_empty() || request.url != url {
            return Err("投送媒体与浏览器请求不匹配".into());
        }
        Some(request)
    };
    let server = shared_media()?;
    server.enable_lan();
    let token = crate::playback::random_mount_token();
    let media_title;
    let media_url = if !path.is_empty() {
        let source = PathBuf::from(path);
        if !source.is_absolute() || !source.is_file() {
            return Err("本机媒体文件不存在".into());
        }
        media_title = if title.trim().is_empty() {
            source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("本机媒体")
                .to_string()
        } else {
            title.trim().to_string()
        };
        let host = cast_lan_host(device_id)?;
        server.mount(&token, source);
        crate::cast::lan_media_url(server, &token, &host)?
    } else {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://"))
            || url.chars().any(char::is_control)
        {
            return Err("媒体链接必须是有效的 HTTP(S) 地址".into());
        }
        media_title = if title.trim().is_empty() {
            "网页媒体".into()
        } else {
            title.trim().to_string()
        };
        let (spec, explicit_proxy) = coordinator.apply_defaults_to_spec_with_explicit_proxy(
            TaskSpec {
                url: url.to_string(),
                mime_type: browser_request
                    .as_ref()
                    .map(|request| request.mime_type.clone())
                    .unwrap_or_default(),
                credential_ref: browser_request.and_then(|request| request.credential_ref),
                ..TaskSpec::default()
            },
            false,
        )?;
        let (spec, replay) = hydrate_replay_headers(&coordinator.core, spec)?;
        let host = cast_lan_host(device_id)?;
        coordinator.with_explicit_network_policy(&explicit_proxy, || {
            server.mount_proxy(&token, spec, replay)
        })?;
        match crate::cast::lan_media_url(server, &token, &host) {
            Ok(url) => url,
            Err(error) => {
                server.unmount(&token);
                return Err(error);
            }
        }
    };
    if device_id.trim().is_empty() {
        let published_url = media_url.clone();
        let _ = crate::cast::ssdp_notify(&published_url);
        crate::cast::remember_lan_share("局域网播放地址");
        remember_cast_mount(&token, &published_url, &media_title, "");
        return coordinator.lock()?.emit(CoreEvent::CastSession {
            session_generation: crate::cast::session_generation(),
            active: true,
            title: media_title,
            device: "局域网".into(),
            status: "已发布局域网播放地址".into(),
            task_id: String::new(),
            media_url: published_url,
            device_kind: "lan".into(),
            supported_actions: vec!["stop".into()],
            playing: false,
            paused: false,
            position_seconds: 0,
            duration_seconds: 0,
            position_available: false,
        });
    }
    let device = match crate::cast::play_on_device(device_id, &media_url, &media_title) {
        Ok(device) => device,
        Err(error) => {
            server.unmount(&token);
            return Err(error);
        }
    };
    let playback = crate::cast::last_session_status();
    remember_cast_mount(&token, &media_url, &media_title, "");
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title: media_title,
        device,
        status: if playback.device_kind == "tvbox" {
            "已推送到 TVBox".into()
        } else {
            "正在投屏".into()
        },
        task_id: String::new(),
        media_url,
        device_kind: playback.device_kind,
        supported_actions: playback.supported_actions,
        playing: playback.playing,
        paused: playback.paused,
        position_seconds: playback.position_seconds,
        duration_seconds: playback.duration_seconds,
        position_available: playback.position_available,
    })
}

fn probe_command(
    coordinator: &CoreCoordinator,
    url: &str,
    spec: Option<&TaskSpec>,
) -> Result<Vec<EventEnvelope>, String> {
    reject_task_url(url)?;
    let mut spec = spec.cloned().unwrap_or_default();
    spec.url = url.to_string();
    // Read-only URL probing never writes to disk; ignore editor target paths so
    // custom folders outside the default download root do not trip untrusted-dir guards.
    spec.download_dir.clear();
    spec.work_dir.clear();
    spec.filename.clear();
    spec.body_path.clear();
    let explicit_headers: BTreeMap<String, String> = spec
        .headers
        .iter()
        .filter(|(key, value)| header_value_allowed(key, value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let (spec, explicit_proxy) =
        coordinator.apply_defaults_to_spec_with_explicit_proxy(spec, false)?;
    let (mut spec, replay) = hydrate_replay_headers(&coordinator.core, spec)?;
    for (key, value) in &explicit_headers {
        let stale: Vec<String> = spec
            .headers
            .keys()
            .filter(|existing| existing.eq_ignore_ascii_case(key))
            .cloned()
            .collect();
        for old_key in stale {
            spec.headers.remove(&old_key);
        }
        spec.headers.insert(key.clone(), value.clone());
    }
    let replay =
        crate::credentials::apply_explicit_headers_to_replay_json(&replay, url, &explicit_headers);
    let headers = std::mem::take(&mut spec.headers).into_iter().collect();
    let result = coordinator.with_explicit_network_policy(&explicit_proxy, || {
        with_replay_json(&replay, || {
            crate::recognize::probe_with_harvest_context(url, &headers, &spec.proxy, Some(&spec))
        })
    });
    match result {
        Ok((kind, label, variants, harvest)) => {
            let mut events = coordinator.lock()?.emit(CoreEvent::ProbeResult {
                url: url.to_string(),
                resource_kind: kind,
                label: label.clone(),
                variants,
            })?;
            if !harvest.is_empty() {
                let min = coordinator
                    .settings()
                    .map(|item| item.harvest_minimum_bytes)
                    .unwrap_or(0);
                events.extend(
                    coordinator.lock()?.emit(CoreEvent::HarvestResult {
                        url: url.to_string(),
                        links: harvest
                            .into_iter()
                            .filter(|link| min == 0 || link.size_hint == 0 || link.size_hint >= min)
                            .map(|link| crate::HarvestCandidate {
                                url: link.url,
                                filename: link.filename,
                                extension: link.extension,
                                category: link.category,
                                size: link.size_hint,
                            })
                            .collect(),
                    })?,
                );
            }
            Ok(events)
        }
        Err(error) => coordinator.lock()?.emit(CoreEvent::Error {
            code: "probe_failed".into(),
            message: error,
        }),
    }
}

fn probe_torrent_command(
    coordinator: &CoreCoordinator,
    source: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let settings = coordinator.settings()?;
    if is_http_source_url(source)
        && !crate::net_policy::url_allowed(source, &settings.allowed_hosts)
    {
        return Err("下载地址不在允许的域名范围内".into());
    }
    let proxy = coordinator.transfer_proxy(&settings_proxy(&settings, source))?;
    let meta = coordinator.with_explicit_network_policy("", || {
        crate::torrent_engine::probe_torrent_source(
            source,
            &std::collections::HashMap::new(),
            &proxy,
            settings.bt_enable_dht,
        )
    })?;
    coordinator.lock()?.emit(CoreEvent::TorrentProbeResult {
        source: source.to_string(),
        name: meta.name,
        total_size: meta.length,
        files: meta.files,
        magnet: meta.magnet,
    })
}

fn select_torrent_files_command(
    coordinator: &CoreCoordinator,
    source: &str,
    selections: &[crate::TorrentFileSelection],
) -> Result<Vec<EventEnvelope>, String> {
    let settings = coordinator.settings()?;
    if is_http_source_url(source)
        && !crate::net_policy::url_allowed(source, &settings.allowed_hosts)
    {
        return Err("下载地址不在允许的域名范围内".into());
    }
    let proxy = coordinator.transfer_proxy(&settings_proxy(&settings, source))?;
    let meta = coordinator.with_explicit_network_policy("", || {
        crate::torrent_engine::probe_torrent_source(
            source,
            &std::collections::HashMap::new(),
            &proxy,
            settings.bt_enable_dht,
        )
    })?;
    let selections = crate::torrent_engine::validate_torrent_selection(&meta, selections)?;
    let total_size = meta
        .files
        .iter()
        .filter(|file| {
            selections
                .iter()
                .any(|item| item.index == file.index && item.selected)
        })
        .map(|file| file.size)
        .sum();
    coordinator.lock()?.emit(CoreEvent::TorrentSelectionResult {
        source: source.to_string(),
        selections,
        total_size,
    })
}

fn task_torrent_files(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    if spec.resource_kind != crate::ResourceKind::Torrent {
        return Err("该任务不是 BT 任务".into());
    }
    let net_policy = task_network_policy_context(&coordinator.core, task_id, &spec)?;
    let (hydrated, replay) = hydrate_replay_headers(&coordinator.core, spec.clone())?;
    let headers = hydrated
        .headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let settings = coordinator.settings()?;
    let probe_proxy = coordinator.transfer_proxy(&resolve_torrent_metadata_proxy(
        &settings,
        &hydrated.url,
        &net_policy.spec_proxy,
    ))?;
    let scoped_replay = if is_http_source_url(&hydrated.url) {
        replay.as_str()
    } else {
        ""
    };
    let meta = crate::net_policy::with_network_policy(Some(net_policy), || {
        with_replay_json(scoped_replay, || {
            crate::torrent_engine::probe_torrent_source(
                &hydrated.url,
                &headers,
                &probe_proxy,
                settings.bt_enable_dht,
            )
        })
    })?;
    let selections =
        crate::torrent_engine::validate_torrent_selection(&meta, &hydrated.torrent_selection)?;
    let total_size = selected_torrent_bytes(&meta.files, &selections);
    coordinator.lock()?.emit(CoreEvent::TaskTorrentFiles {
        task_id: task_id.to_string(),
        source: hydrated.url,
        files: meta.files,
        selections,
        total_size,
    })
}

fn set_task_torrent_files(
    coordinator: &CoreCoordinator,
    task_id: &str,
    selections: &[crate::TorrentFileSelection],
) -> Result<Vec<EventEnvelope>, String> {
    let task = coordinator
        .lock()?
        .snapshot(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    if matches!(
        task.status.as_str(),
        "completed" | "done" | "checking" | "canceled"
    ) || task.stage == "checking"
    {
        return Err("BT 任务已进入交付阶段或已结束，不能再修改文件选择".into());
    }
    let mut spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    if spec.resource_kind != crate::ResourceKind::Torrent {
        return Err("该任务不是 BT 任务".into());
    }
    let net_policy = task_network_policy_context(&coordinator.core, task_id, &spec)?;
    let (hydrated, replay) = hydrate_replay_headers(&coordinator.core, spec.clone())?;
    let headers = hydrated
        .headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let settings = coordinator.settings()?;
    let probe_proxy = coordinator.transfer_proxy(&resolve_torrent_metadata_proxy(
        &settings,
        &hydrated.url,
        &net_policy.spec_proxy,
    ))?;
    let scoped_replay = if is_http_source_url(&hydrated.url) {
        replay.as_str()
    } else {
        ""
    };
    let meta = crate::net_policy::with_network_policy(Some(net_policy), || {
        with_replay_json(scoped_replay, || {
            crate::torrent_engine::probe_torrent_source(
                &hydrated.url,
                &headers,
                &probe_proxy,
                settings.bt_enable_dht,
            )
        })
    })?;
    spec.torrent_selection = crate::torrent_engine::validate_torrent_selection(&meta, selections)?;
    if !spec
        .torrent_selection
        .iter()
        .any(|selection| selection.selected)
    {
        return Err("至少选择一个 BT 文件".into());
    }
    {
        let mut core = coordinator.lock()?;
        let current = core.snapshot(task_id).ok_or("BT 任务已不存在")?;
        if matches!(
            current.status.as_str(),
            "completed" | "done" | "checking" | "canceled"
        ) || current.stage == "checking"
        {
            return Err("BT 任务已进入交付阶段或已结束，不能再修改文件选择".into());
        }
        let paths = TaskPaths::for_task(task_id, &spec)?;
        write_torrent_selection(&paths.torrent_selection, &spec.torrent_selection)?;
        core.replace_spec(task_id, spec.clone())?;
    }
    let total_size = selected_torrent_bytes(&meta.files, &spec.torrent_selection);
    let mut events = coordinator.lock()?.emit(CoreEvent::TaskTorrentFiles {
        task_id: task_id.to_string(),
        source: spec.url,
        files: meta.files,
        selections: spec.torrent_selection,
        total_size,
    })?;
    events.extend(coordinator.lock()?.emit(CoreEvent::Toast {
        level: "torrent_selection".into(),
        message: if matches!(task.status.as_str(), "downloading" | "recording") {
            "BT 文件选择已更新；取消项停止后续请求，新增项已进入 Piece 调度".into()
        } else {
            "BT 文件选择已保存，将在开始或恢复时生效".into()
        },
    })?);
    Ok(events)
}

fn selected_torrent_bytes(
    files: &[crate::TorrentFileEntry],
    selections: &[crate::TorrentFileSelection],
) -> u64 {
    files
        .iter()
        .filter(|file| {
            selections.iter().any(|selection| {
                selection.index == file.index && selection.path == file.path && selection.selected
            })
        })
        .map(|file| file.size)
        .sum()
}

fn harvest_page(
    coordinator: &CoreCoordinator,
    url: &str,
    referer: &str,
    probe_urls: &[String],
) -> Result<Vec<EventEnvelope>, String> {
    reject_task_url(url)?;
    let mut headers = std::collections::HashMap::new();
    if !referer.trim().is_empty() {
        reject_task_url(referer)?;
        headers.insert("Referer".into(), referer.trim().to_string());
    }
    let settings = coordinator.settings()?;
    if !crate::net_policy::url_allowed(url, &settings.allowed_hosts) {
        return Err("下载地址不在允许的域名范围内".into());
    }
    if !probe_urls.is_empty() {
        if probe_urls.len() > 100 {
            return Err("一次最多读取 100 个链接的大小".into());
        }
        let links = coordinator.with_explicit_network_policy("", || {
            let mut links = Vec::new();
            for candidate in probe_urls {
                let candidate = candidate.trim();
                if !candidate.starts_with("http://") && !candidate.starts_with("https://") {
                    continue;
                }
                if reject_task_url(candidate).is_err()
                    || !crate::net_policy::url_allowed(candidate, &settings.allowed_hosts)
                {
                    continue;
                }
                let job = crate::http_engine::Job {
                    url: candidate.to_string(),
                    headers: headers.clone(),
                    // 大小探测没有成品，留空以跳过下载后缀元数据落盘。
                    output: PathBuf::new(),
                    connections: 1,
                    chunk_bytes: 1024 * 1024,
                    total: 0,
                    sequential: true,
                    resume_from: 0,
                    proxy: coordinator.transfer_proxy(&settings_proxy(&settings, candidate))?,
                    resource_key: candidate.to_string(),
                    etag: String::new(),
                    last_modified: String::new(),
                    control: PathBuf::new(),
                    progress: PathBuf::new(),
                    method: "GET".into(),
                    body_path: PathBuf::new(),
                    mirrors: Vec::new(),
                    replay_json: String::new(),
                    curl_body_limit: None,
                    range_stop: None,
                    installer_download: false,
                    origin_boundary: String::new(),
                };
                let size = crate::http_engine::probe_resource(&job)
                    .ok()
                    .and_then(|probe| probe.total)
                    .unwrap_or(0);
                links.push(crate::HarvestCandidate {
                    url: candidate.to_string(),
                    size,
                    ..Default::default()
                });
            }
            Ok(links)
        })?;
        return coordinator.lock()?.emit(CoreEvent::HarvestProbeResult {
            url: url.to_string(),
            links,
        });
    }
    let proxy = coordinator.transfer_proxy(&settings_proxy(&settings, url))?;
    let (_, _, _, harvest) = coordinator.with_explicit_network_policy("", || {
        crate::recognize::probe_with_harvest_context(url, &headers, &proxy, None)
    })?;
    coordinator.lock()?.emit(CoreEvent::HarvestResult {
        url: url.to_string(),
        links: harvest
            .into_iter()
            .map(|link| crate::HarvestCandidate {
                url: link.url,
                filename: link.filename,
                extension: link.extension,
                category: link.category,
                size: link.size_hint,
            })
            .collect(),
    })
}

fn push_task_tvbox(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let _operation = cast_operation().lock().map_err(|_| "投屏操作锁不可用")?;
    let loopback = mount_task_url(coordinator, task_id, shared_media()?)?;
    let token = media_token_from_url(&loopback).ok_or_else(|| "播放地址无效".to_string())?;
    let server = shared_media()?;
    server.enable_lan();
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let endpoint = coordinator
        .lock()?
        .store()
        .setting_string("tvbox_endpoint", "")?;
    if endpoint.trim().is_empty() {
        return Err("请先在设置里填写 TVBox 地址".into());
    }
    let host = crate::cast::endpoint_lan_ipv4(&endpoint)
        .map(|ip| ip.to_string())
        .ok_or_else(|| "无法确定到 TVBox 的局域网出口地址".to_string())?;
    let url = crate::cast::lan_media_url(server, &token, &host)?;
    let title = if spec.title.is_empty() {
        spec.filename
    } else {
        spec.title
    };
    if let Err(error) = crate::cast::push_tvbox(&endpoint, &url, &title) {
        server.unmount(&token);
        return Err(error);
    }
    crate::cast::remember_tvbox(&endpoint);
    remember_cast_mount(&token, &url, &title, task_id);
    coordinator.lock()?.emit(CoreEvent::CastSession {
        session_generation: crate::cast::session_generation(),
        active: true,
        title,
        device: format!("TVBox · {endpoint}"),
        status: "已推送到 TVBox".into(),
        task_id: task_id.to_string(),
        media_url: url,
        device_kind: "tvbox".into(),
        supported_actions: vec!["stop".into()],
        playing: false,
        paused: false,
        position_seconds: 0,
        duration_seconds: 0,
        position_available: false,
    })
}

fn prepend_configured_tvbox(devices: &mut Vec<crate::CastDeviceInfo>, configured_endpoint: &str) {
    let endpoint = configured_endpoint.trim().trim_end_matches('/').to_string();
    if endpoint.is_empty()
        || devices.iter().any(|device| {
            device.service_type.eq_ignore_ascii_case("tvbox")
                && device
                    .control_url
                    .trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(&endpoint)
        })
    {
        return;
    }
    devices.insert(
        0,
        crate::CastDeviceInfo {
            id: "tvbox:configured".into(),
            label: format!("TVBox · {endpoint}"),
            location: endpoint.clone(),
            control_url: endpoint,
            service_type: "tvbox".into(),
        },
    );
}

fn discover_cast(coordinator: &CoreCoordinator, mode: &str) -> Result<Vec<EventEnvelope>, String> {
    let timeout = Duration::from_millis(2500);
    #[cfg(test)]
    let timeout = if std::env::var_os("HLS_V7_CAST_NULL").is_some() {
        Duration::from_millis(1)
    } else {
        timeout
    };
    let normalized_mode = if mode.eq_ignore_ascii_case("tvbox") {
        "tvbox"
    } else if mode.eq_ignore_ascii_case("cast") {
        "cast"
    } else {
        ""
    };
    let mut devices = crate::cast::discover_devices_for_mode(timeout, normalized_mode)?;
    if normalized_mode != "cast" {
        if let Ok(endpoint) = coordinator
            .lock()
            .and_then(|core| core.store().setting_string("tvbox_endpoint", ""))
        {
            prepend_configured_tvbox(&mut devices, &endpoint);
        }
    }
    let message = if devices.is_empty() {
        if normalized_mode == "tvbox" {
            "没有发现 TVBox 接收端，可填写手工地址".to_string()
        } else {
            "没有发现 DLNA / Chromecast，仍可发布局域网播放地址".to_string()
        }
    } else {
        format!(
            "发现 {} 个{}",
            devices.len(),
            if normalized_mode == "tvbox" {
                "TVBox 接收端"
            } else {
                "投屏设备"
            }
        )
    };
    let message = if crate::cast::tun_mode_active() {
        format!("{message}；已识别 TUN 模式并使用物理局域网")
    } else {
        message
    };
    crate::cast::remember_devices(devices.clone());
    let mut core = coordinator.lock()?;
    let mut events = core.emit(CoreEvent::CastDevices { devices })?;
    events.extend(core.emit(CoreEvent::Toast {
        level: "info".into(),
        message,
    })?);
    Ok(events)
}

fn settings_proxy(settings: &CoreSettings, url: &str) -> String {
    crate::net_policy::effective_proxy(
        &settings.proxy_mode,
        &settings.proxy_url,
        &settings.proxy_bypass,
        url,
        "",
    )
}

fn check_update(coordinator: &CoreCoordinator, silent: bool) -> Result<Vec<EventEnvelope>, String> {
    // 网络请求完成后再获取任务/数据库共享锁，避免阻塞进度写入和其他客户端。
    let event = match crate::updater::check_for_update_with_proxy(
        crate::updater::CURRENT_VERSION,
        &coordinator.transfer_proxy(&settings_proxy(
            &coordinator.settings()?,
            crate::updater::LATEST_API,
        ))?,
    ) {
        Ok(info) if info.newer => CoreEvent::UpdateAvailable {
            current: info.current,
            latest: info.latest,
            notes: info.notes,
            release_url: info.html_url,
            installer_name: info.installer_name,
            installer_size: info.installer_size,
            sha256_verified: !info.expected_sha256.is_empty(),
        },
        Ok(info) if !silent => CoreEvent::UpdateCurrent {
            current: info.current,
        },
        Ok(_) => return Ok(Vec::new()),
        Err(error) if !silent => CoreEvent::Error {
            code: "update_failed".into(),
            message: error,
        },
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "silent update check failed: {error}");
            return Ok(Vec::new());
        }
    };
    coordinator.lock()?.emit(event)
}

fn download_update(coordinator: &CoreCoordinator) -> Result<Vec<EventEnvelope>, String> {
    let info = match crate::updater::last_update() {
        Some(info) => info,
        None => crate::updater::check_for_update_with_proxy(
            crate::updater::CURRENT_VERSION,
            &coordinator.transfer_proxy(&settings_proxy(
                &coordinator.settings()?,
                crate::updater::LATEST_API,
            ))?,
        )?,
    };
    if !info.newer {
        return coordinator.lock()?.emit(CoreEvent::UpdateCurrent {
            current: info.current,
        });
    }
    let path = crate::updater::download_installer_with_proxy(
        &info,
        &coordinator.transfer_proxy(&settings_proxy(
            &coordinator.settings()?,
            &info.installer_url,
        ))?,
    )?;
    let identity = crate::updater::verify_installer_identity(&path, &info.latest)?;
    coordinator.lock()?.emit(CoreEvent::UpdateReady {
        latest: info.latest,
        installer_path: path.display().to_string(),
        sha256: info.expected_sha256,
        product_name: identity.product_name,
        product_version: identity.product_version,
        upgrade_code: identity.upgrade_code,
    })
}

fn install_update(
    coordinator: &CoreCoordinator,
    workbench_pid: u32,
) -> Result<Vec<EventEnvelope>, String> {
    let info = crate::updater::last_update()
        .ok_or_else(|| "没有已确认的新版本，请重新检查更新".to_string())?;
    if !info.newer {
        return Err("当前已经是最新版本".into());
    }
    let path = crate::updater::download_installer_with_proxy(
        &info,
        &coordinator.transfer_proxy(&settings_proxy(
            &coordinator.settings()?,
            &info.installer_url,
        ))?,
    )?;
    crate::updater::verify_installer_identity(&path, &info.latest)?;
    let tracked = coordinator.prepare_for_update_tracking(Duration::from_secs(15))?;
    let launch = match crate::updater::launch_update_helper(&path, &info.latest, workbench_pid) {
        Ok(launch) => launch,
        Err(error) => {
            let rollback = coordinator.lock().and_then(|mut core| {
                let sequence = core.latest_sequence();
                let rollback: Vec<_> = tracked
                    .into_iter()
                    .filter_map(|id| core.snapshot(&id).cloned())
                    .map(|snapshot| EventEnvelope {
                        sequence,
                        event: CoreEvent::TaskUpdated { snapshot },
                    })
                    .collect();
                core.store_mut().apply_events(&rollback)
            });
            coordinator.update_shutdown.store(false, Ordering::SeqCst);
            if let Err(rollback_error) = rollback {
                return Err(format!(
                    "{error}; update checkpoint rollback failed: {rollback_error}"
                ));
            }
            return Err(error);
        }
    };
    coordinator.lock()?.emit(CoreEvent::UpdateInstallStarted {
        latest: info.latest,
        install_log: launch.log_path.display().to_string(),
        result_path: launch.result_path.display().to_string(),
    })
}

fn open_completed(
    coordinator: &CoreCoordinator,
    task_id: &str,
    folder: bool,
) -> Result<(), String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let published = resolved_task_output(&*coordinator.lock()?, task_id, &paths);
    let target = if folder {
        if published.is_dir() {
            published
        } else {
            published
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(published)
        }
    } else {
        published
    };
    open_path(&target)
}

fn copy_completed_file(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let published = resolved_task_output(&*coordinator.lock()?, task_id, &paths);
    crate::write_clipboard_files(std::slice::from_ref(&published))?;
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: "copy_file".into(),
        message: format!("已复制文件 {}", published.display()),
    })
}

fn drag_completed_file(
    coordinator: &CoreCoordinator,
    task_id: &str,
) -> Result<Vec<EventEnvelope>, String> {
    let spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let paths = TaskPaths::for_task(task_id, &spec)?;
    let published = resolved_task_output(&*coordinator.lock()?, task_id, &paths);
    if crate::completed_file_drag(&published)? == hls_client::file_transfer::DragOutcome::Canceled {
        return Ok(Vec::new());
    }
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: "drag_file".into(),
        message: format!("可拖到资源管理器 {}", published.display()),
    })
}

fn set_task_speed(
    coordinator: &CoreCoordinator,
    task_id: &str,
    kib: u32,
) -> Result<Vec<EventEnvelope>, String> {
    let mut spec = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    spec.speed_limit_kib = kib;
    coordinator.lock()?.replace_spec(task_id, spec)?;
    crate::net_policy::configure_scoped_limit(&format!("task:{task_id}"), u64::from(kib));
    coordinator.lock()?.emit(CoreEvent::Toast {
        level: "speed".into(),
        message: if kib == 0 {
            "已取消任务限速".into()
        } else {
            format!("任务限速 {kib} KiB/s")
        },
    })
}

fn refresh_task_request(
    coordinator: &CoreCoordinator,
    task_id: &str,
    url: &str,
    cookie: &str,
    auto_resume: bool,
) -> Result<Vec<EventEnvelope>, String> {
    reject_task_url(url)?;
    let settings = coordinator.settings()?;
    if !crate::net_policy::url_allowed(url, &settings.allowed_hosts) {
        return Err("地址不在允许的域名白名单中".into());
    }
    if cookie.len() > 16 * 1024 || cookie.contains(['\r', '\n', '\0']) {
        return Err("Cookie 格式无效或长度超过 16 KiB".into());
    }
    if coordinator.lock()?.task_spec(task_id).is_none() {
        return Err(format!("unknown task {task_id}"));
    }
    let mut events = Vec::new();
    if coordinator.worker_is_active(task_id)? {
        let can_pause = coordinator
            .lock()?
            .snapshot(task_id)
            .is_some_and(|task| task.available_actions.iter().any(|item| item == "pause"));
        if can_pause {
            events.extend(coordinator.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: "pause".into(),
            })?);
        }
        coordinator.wait_for_worker_stop(task_id)?;
    }
    let current = coordinator
        .lock()?
        .task_spec(task_id)
        .cloned()
        .ok_or_else(|| format!("unknown task {task_id}"))?;
    let mut spec = current.clone();
    if spec.resource_key.trim().is_empty() && spec.local_source_path.is_none() {
        spec.resource_key = crate::http_engine::canonical_url_key(&current.url);
    }
    drop_cross_origin_task_secrets(&mut spec, &current.url, url);
    spec.url = url.trim().to_string();
    if !cookie.trim().is_empty() {
        spec.headers.insert("Cookie".into(), cookie.trim().into());
        spec = seal_spec_secrets(coordinator, spec)?;
    }
    if let Ok(mut map) = coordinator.retries.lock() {
        map.remove(task_id);
    }
    coordinator
        .lock()?
        .replace_spec_clearing_error(task_id, spec)?;
    events.extend(coordinator.lock()?.emit(CoreEvent::Toast {
        level: "refresh".into(),
        message: if cookie.trim().is_empty() {
            "已更新下载地址".into()
        } else {
            "已更新下载地址和站点凭据".into()
        },
    })?);
    if auto_resume {
        events.extend(coordinator.auto_resume_refreshed_task(task_id)?);
    }
    Ok(events)
}

fn open_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("打开目标为空".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if path.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err("打开目标包含无效空字符".into());
        }
        let file: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        // SAFETY: Both `operation` and `file` are NUL-terminated UTF-16 buffers without
        // interior NULs that outlive `ShellExecuteW`, and optional parameter/directory
        // pointers are null.
        let result = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            )
        };
        if result as isize <= 32 {
            return Err(format!("打开文件失败 ({})", result as isize));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if path.to_string_lossy().contains('\0') {
            return Err("打开目标包含无效空字符".into());
        }
        Err("当前系统不支持打开文件".into())
    }
}

fn player_control(action: &str) -> Result<(), String> {
    let player = shared_player()?;
    match action {
        "status" => Ok(()),
        "hide" => player.hide_embed(),
        "pause" => player.pause(true),
        "resume" | "play" => player.pause(false),
        "fullscreen" => player.set_fullscreen(true),
        "windowed" => player.set_fullscreen(false),
        "pip" => player.set_pip(true),
        "unpip" => player.set_pip(false),
        "stop" => {
            let _thumbnails = crate::player_thumbnail::cancel_and_wait()?;
            player.stop();
            Ok(())
        }
        "vol_up" => player.adjust_volume(10.0),
        "vol_down" => player.adjust_volume(-10.0),
        "mute" => player.toggle_mute(),
        other if other.starts_with("volume:") => player.set_volume(
            other
                .trim_start_matches("volume:")
                .parse::<f64>()
                .map_err(|_| "音量无效")?,
        ),
        "seek_fwd" => player.seek_relative(10.0),
        "seek_back" => player.seek_relative(-10.0),
        other if other.starts_with("speed:") => {
            let speed = other
                .trim_start_matches("speed:")
                .parse::<f64>()
                .map_err(|_| "倍速无效")?;
            player.set_speed(speed)
        }
        other if other.starts_with("seek_to:") => player.seek_absolute(
            other
                .trim_start_matches("seek_to:")
                .parse::<f64>()
                .map_err(|_| "播放时间无效")?,
        ),
        other if other.starts_with("audio:") => {
            player.set_audio_track(other.trim_start_matches("audio:"))
        }
        other if other.starts_with("subtitle:") => {
            player.set_subtitle_track(other.trim_start_matches("subtitle:"))
        }
        other if other.starts_with("embed_hwnd:") => {
            let rest = other.trim_start_matches("embed_hwnd:");
            let (hwnd_text, rect) = rest.split_once(':').unwrap_or((rest, "0,48,720,220"));
            let parent = hwnd_text.parse::<i64>().unwrap_or(0);
            let mut parts = rect.split(',').filter_map(|item| item.parse::<i32>().ok());
            let x = parts.next().unwrap_or(0);
            let y = parts.next().unwrap_or(48);
            let w = parts.next().unwrap_or(720);
            let h = parts.next().unwrap_or(220);
            player.attach_embed_hwnd(parent, x, y, w, h)
        }
        other if other.starts_with("embed_host:") || other.starts_with("embed_main:") => {
            let mut parts = other
                .split_once(':')
                .map(|(_, rect)| rect)
                .unwrap_or("")
                .split(',')
                .filter_map(|item| item.parse::<i32>().ok());
            let x = parts.next().unwrap_or(0);
            let y = parts.next().unwrap_or(48);
            let w = parts.next().unwrap_or(720);
            let h = parts.next().unwrap_or(220);
            let title = if other.starts_with("embed_main:") {
                "HLS Downloader"
            } else {
                crate::player::PLAYER_WINDOW_TITLE
            };
            player.attach_embed_host(title, x, y, w, h)
        }
        _ => Err(format!("unknown player action {action}")),
    }
}

fn player_control_events(
    coordinator: &CoreCoordinator,
    action: &str,
    expected_generation: Option<u64>,
) -> Result<Vec<EventEnvelope>, String> {
    let state = {
        let mut state = player_ui_state()
            .lock()
            .map_err(|_| "player state lock".to_string())?;
        if expected_generation
            .is_some_and(|generation| !state.active || generation != state.session_generation)
        {
            return Err("播放会话已改变，请刷新播放器状态".into());
        }
        player_control(action)?;
        match action {
            "pause" => {
                state.paused = true;
                state.status = "PAUSED".into();
            }
            "resume" | "play" => {
                state.active = true;
                state.paused = false;
                state.status = "PLAYING".into();
            }
            "stop" => {
                state.release_mount();
                state.active = false;
                state.paused = false;
                state.status = "STOPPED".into();
            }
            "fullscreen" => state.status = "FULLSCREEN".into(),
            "windowed" => state.status = "PLAYING".into(),
            "pip" => state.status = "PIP".into(),
            "unpip" => state.status = "PLAYING".into(),
            other if other.starts_with("speed:") => {
                if let Ok(speed) = other.trim_start_matches("speed:").parse::<f64>() {
                    if speed.is_finite() {
                        state.speed = speed.clamp(0.25, 4.0);
                    }
                }
                state.status = if state.paused {
                    "PAUSED".into()
                } else {
                    "PLAYING".into()
                };
            }
            _ => {}
        }
        state.clone()
    };
    emit_player_session(coordinator, &state)
}

fn shared_local_media() -> Result<&'static crate::playback::MediaServer, String> {
    static SERVER: OnceLock<Result<crate::playback::MediaServer, String>> = OnceLock::new();
    match SERVER.get_or_init(crate::playback::MediaServer::start_local) {
        Ok(server) => Ok(server),
        Err(error) => Err(error.clone()),
    }
}

fn shared_media() -> Result<&'static crate::playback::MediaServer, String> {
    static SERVER: std::sync::OnceLock<Result<crate::playback::MediaServer, String>> =
        std::sync::OnceLock::new();
    match SERVER.get_or_init(crate::playback::MediaServer::start) {
        Ok(server) => Ok(server),
        Err(error) => Err(error.clone()),
    }
}

fn shared_player() -> Result<&'static crate::player::Player, String> {
    static PLAYER: std::sync::OnceLock<crate::player::Player> = std::sync::OnceLock::new();
    Ok(PLAYER.get_or_init(crate::player::Player::default))
}

#[derive(Debug)]
struct Progress {
    downloaded: u64,
    total: u64,
    status: String,
}

fn read_progress(path: &Path) -> Option<Progress> {
    let value: Value =
        serde_json::from_str(&crate::task_control::read_progress_file(path)?).ok()?;
    Some(Progress {
        downloaded: value.get("downloaded")?.as_u64()?,
        total: value.get("total").and_then(Value::as_u64).unwrap_or(0),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

#[cfg(test)]
std::thread_local! {
    static BEFORE_COMPLETED_CACHE_CLEANUP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
mod tests;
