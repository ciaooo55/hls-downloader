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

mod handoff;
#[cfg(test)]
use handoff::*;
mod task_intake;
use crate::credentials::sensitive_header_name;
use task_intake::*;
mod scheduling;
mod worker;
use scheduling::*;
mod networking;
pub(crate) use networking::task_throttle_context;
use networking::*;
mod publication;
use publication::*;
mod execution;
use execution::*;
mod http_transfer;
use http_transfer::*;
mod progress;
use progress::*;
mod player_session;
use player_session::*;
mod media_source;
use media_source::*;
pub(crate) use media_source::{playable_http_total, playable_task_playlist};
mod cast_session;
use cast_session::*;
mod resource_commands;
use resource_commands::*;
mod updates;
use updates::*;
mod task_actions;
use task_actions::*;

mod paths;
mod settings;

pub use paths::TaskPaths;
use settings::{keep_temp_files, keep_temp_files_setting, validate_queue_profiles};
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
    crate::looks_like_metalink(url) || crate::link_file::local_source_path(url).is_some()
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

fn lock_core(
    shared: &Mutex<PersistentCore>,
) -> Result<std::sync::MutexGuard<'_, PersistentCore>, String> {
    match shared.lock() {
        Ok(core) => Ok(core),
        Err(error) => {
            let mut core = error.into_inner();
            core.recover_runtime()
                .map_err(|error| format!("restore poisoned Core: {error}"))?;
            sync_configured_ffmpeg(core.store());
            shared.clear_poison();
            crate::record_runtime_log(
                "core_state_recovered",
                serde_json::json!({"sequence": core.latest_sequence()}),
            );
            Ok(core)
        }
    }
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
        if !set.insert(task_id.to_string()) {
            return Err("任务正在删除中".into());
        }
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
        lock_core(&self.core)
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
            let missing = !resolved_snapshot_output(Some(&task), &paths).is_file();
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
            "" | crate::net_policy::INVALID_MANUAL_PROXY => ("inherit".to_string(), String::new()),
            other if proxy_url_allowed(other) => ("manual".to_string(), other.to_string()),
            _ => ("inherit".to_string(), String::new()),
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
            level: hls_protocol::ToastLevel::Success,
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
            let tracked = self.prepare_for_update_tracking(Duration::from_secs(8))?;
            let result = self.dispatch_inner(command).and_then(|mut events| {
                let mut core = self.lock()?;
                events.extend(core.emit(CoreEvent::Shutdown)?);
                core.flush_for_shutdown()?;
                Ok(events)
            });
            return match result {
                Ok(events) => Ok(events),
                Err(error) => match self.abort_prepared_shutdown(tracked) {
                    Ok(()) => Err(error),
                    Err(rollback) => Err(format!("{error}; shutdown rollback failed: {rollback}")),
                },
            };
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
                        Some((task.task_id.clone(), spec.audio_url.clone()))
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
        if matches!(
            command,
            CoreCommand::DownloadUpdate | CoreCommand::InstallUpdate { .. }
        ) && hls_client::portable_v7_root().is_some()
        {
            return Err("便携版不能通过 MSI 更新，请从发布页下载便携包".into());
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
            return self.lock()?.emit(CoreEvent::PowerActionCleared {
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
            return self.lock()?.emit(CoreEvent::PowerActionCleared {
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
            let mut core = self.lock()?;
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
}

#[cfg(test)]
std::thread_local! {
    static BEFORE_COMPLETED_CACHE_CLEANUP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
mod tests;
