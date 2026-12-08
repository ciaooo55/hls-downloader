//! Python-free Native Messaging front-end for the v7 Rust Core.
//!
//! Chrome and Firefox keep this process alive through a Native Messaging port.
//! One session therefore owns one durable Core connection plus its short-lived
//! handoff offers. No HTTP request or Python process is required on this path.

mod backend;
mod handoffs;
mod media_push;
mod resources;
use resources::*;
mod transport;
use transport::*;
mod framing;
use framing::*;

use crate::contract::BrowserHandoff as Handoff;
use crate::{
    CoreCommand, CoreEvent, CoreIpcClient, CredentialVault, EventEnvelope, MediaPushRequest,
    ResourceKind, ResourceOffer, TaskSnapshot, TaskSpec, V7_PROTOCOL_NAME, V7_PROTOCOL_VERSION,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{
    io::{self, Read, Write},
    thread,
    time::Duration,
};

const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Chrome/Firefox 对 Host → 浏览器的单条消息硬上限为 1 MiB (1,048,576 字节)；
/// 预留安全帧头与编码余量，单条响应载荷上限设为 1,000,000 字节。
const MAX_OUTBOUND_MESSAGE_BYTES: usize = 1_000_000;
const _: () = assert!(MAX_OUTBOUND_MESSAGE_BYTES <= 1024 * 1024);
const DEFAULT_POPUP_SPEED_LIMIT_KIB: u64 = 1024;
const RECOMMENDED_EXTENSION_VERSION: &str = env!("CARGO_PKG_VERSION");
const MINIMUM_EXTENSION_VERSION: &str = env!("CARGO_PKG_VERSION");
const EXTENSION_RELEASE_URL: &str = "https://github.com/ciaooo55/hls-downloader/releases";
static NEXT_HANDOFF: AtomicU64 = AtomicU64::new(1);

static NEXT_WORKBENCH: AtomicU64 = AtomicU64::new(1);

/// What a workbench readiness poll observed after `since_sequence`.
#[derive(Debug, PartialEq, Eq)]
enum WorkbenchObservation {
    Ready,
    Failed,
    Waiting,
}

fn observe_workbench(
    events: &[EventEnvelope],
    since_sequence: u64,
    launch_id: &str,
) -> WorkbenchObservation {
    let mut observation = WorkbenchObservation::Waiting;
    for envelope in events
        .iter()
        .filter(|envelope| envelope.sequence > since_sequence)
    {
        match &envelope.event {
            // 一次成功即视为可用；之后的失败可能来自另一个重复窗口，不覆盖已就绪。
            CoreEvent::UiReady {
                launch_id: id,
                surface,
            } if id == launch_id && surface == "main" => return WorkbenchObservation::Ready,
            CoreEvent::UiReady {
                launch_id: id,
                surface,
            } if id == launch_id && surface == "main_failed" => {
                observation = WorkbenchObservation::Failed
            }
            _ => {}
        }
    }
    observation
}

struct NativeHostSession {
    core: HostCore,
    media_push_ui_request_id: Option<String>,
    #[cfg(test)]
    presenter_waker: Option<Box<dyn FnMut() -> Result<(), String>>>,
    #[cfg(test)]
    workbench_opener: Option<Box<dyn FnMut() -> Result<(), String>>>,
}

#[allow(clippy::large_enum_variant)]
enum HostCore {
    #[cfg(test)]
    Local(crate::PersistentCore),
    Remote(CoreIpcClient),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PopupSettingsSnapshot {
    takeover_enabled: bool,
    takeover_minimum_bytes: u64,
    quick_download_enabled: bool,
    speed_limit_enabled: bool,
    speed_limit_kib: u64,
    tvbox_configured: bool,
}

impl NativeHostSession {
    fn open_existing() -> Result<Self, String> {
        Ok(Self::from_backend(HostCore::Remote(connect_existing_core(
            Duration::from_millis(25),
        )?)))
    }

    fn open_or_start(explicit_autostart: bool) -> Result<Self, String> {
        Ok(Self::from_backend(HostCore::Remote(connect_or_start_core(
            explicit_autostart,
        )?)))
    }

    fn open_for_policy(
        policy: CoreConnectPolicy,
        explicit_autostart: bool,
    ) -> Result<Self, String> {
        match policy {
            CoreConnectPolicy::ExistingOnly => Self::open_existing(),
            CoreConnectPolicy::AllowAutostart => Self::open_or_start(explicit_autostart),
        }
    }

    #[cfg(test)]
    fn in_memory() -> Result<Self, String> {
        Ok(Self::from_backend(HostCore::Local(
            crate::PersistentCore::in_memory()?,
        )))
    }

    fn from_backend(core: HostCore) -> Self {
        Self {
            core,
            media_push_ui_request_id: None,
            #[cfg(test)]
            presenter_waker: None,
            #[cfg(test)]
            workbench_opener: None,
        }
    }

    #[cfg(test)]
    fn with_presenter_waker(mut self, waker: impl FnMut() -> Result<(), String> + 'static) -> Self {
        self.presenter_waker = Some(Box::new(waker));
        self
    }

    #[cfg(test)]
    fn with_workbench_opener(
        mut self,
        opener: impl FnMut() -> Result<(), String> + 'static,
    ) -> Self {
        self.workbench_opener = Some(Box::new(opener));
        self
    }

    fn dispatch(&mut self, message: &Value) -> Result<Value, String> {
        let operation = message
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| "Native Messaging 缺少 op".to_string())?;
        match operation {
            "subtitle" => {
                let mut request = message.get("request").cloned().unwrap_or(json!({}));
                if !request.is_object() {
                    return Err("字幕请求必须是对象".into());
                }
                if request.get("action").and_then(Value::as_str) == Some("configure") {
                    return Err("请在主程序“设置 → 字幕翻译”中修改字幕配置".into());
                }
                request["owner"] = json!(message
                    .get("client_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""));
                match &mut self.core {
                    HostCore::Remote(client) => {
                        match client.request(&crate::CorePipeRequest::Subtitle {
                            request_id: 1,
                            request,
                        })? {
                            crate::CorePipeResponse::Subtitle { result, .. } => Ok(result),
                            crate::CorePipeResponse::Error { message, .. } => Err(message),
                            _ => Err("桌面端不支持在线字幕，请更新 HLS Downloader".into()),
                        }
                    }
                    #[cfg(test)]
                    HostCore::Local(_) => Err("字幕服务需要常驻 Core".into()),
                }
            }
            "ping" => self.ping(),
            "activate" => self.activate(),
            "workbench_status" => self.workbench_status(message),
            "offer" => self.offer(message, false),
            "recover_offer" => {
                if field(resource_payload(message)?, "client_request_id")
                    .trim()
                    .is_empty()
                {
                    return Err("恢复交接缺少原始请求编号".into());
                }
                self.offer(message, false)
            }
            "offer_local_file" => self.offer(message, true),
            "download" => self.download(message),
            "handoff_status" => self.handoff_status(message),
            "accept_handoff" => self.accept_handoff(message),
            "reject_handoff" => self.reject_handoff(message),
            "set_takeover_settings" => self.set_takeover_settings(message),
            "media_push" => self.media_push(message),
            "media_push_status" => self.media_push_status(message),
            _ => Err(format!("不支持的 Native Messaging 操作: {operation}")),
        }
    }

    /// Staged desktop activation. The response never claims the workbench is
    /// open: callers poll `workbench_status` until Core relays `UiReady`.
    fn activate(&mut self) -> Result<Value, String> {
        match self.core.request_workbench() {
            Ok((launch_id, since_sequence)) => Ok(json!({
                "ok": true,
                "activated": true,
                "stage": "launching",
                "launch_id": launch_id,
                "since_sequence": since_sequence,
                "verifiable": true,
            })),
            Err(error) => {
                if let Some(("core", detail)) = error.split_once(':') {
                    if is_pipe_transport_error(detail) {
                        return Err(detail.to_string());
                    }
                }
                let (code, detail) = match error.split_once(':') {
                    Some(("core", detail)) => ("core_unreachable", detail.to_string()),
                    Some(("spawn", detail)) => ("workbench_spawn_failed", detail.to_string()),
                    _ => ("workbench_spawn_failed", error.clone()),
                };
                Ok(json!({
                    "ok": false,
                    "code": code,
                    "stage": if code == "core_unreachable" { "core" } else { "workbench" },
                    "error": detail,
                }))
            }
        }
    }

    fn workbench_status(&mut self, message: &Value) -> Result<Value, String> {
        let launch_id = message
            .get("launch_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 80)
            .ok_or("缺少工作台启动编号")?;
        let since_sequence = message
            .get("since_sequence")
            .and_then(Value::as_u64)
            .ok_or_else(|| "缺少工作台启动序号".to_string())?;
        // 每次最多占用宿主端口 1.5 秒，避免阻塞同一端口上的下载交接。
        let wait_ms = message
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(1_200)
            .min(1_500);
        let batch = match self.core.events_after(since_sequence, wait_ms) {
            Ok(result) => result,
            Err(error) if is_pipe_transport_error(&error) => return Err(error),
            Err(error) => {
                let mut response = core_unreachable_response();
                response["error"] = json!(error);
                return Ok(response);
            }
        };
        if batch.resync_required {
            return Ok(json!({ "ok": false, "code": "launch_status_lost" }));
        }
        let observation = observe_workbench(&batch.events, since_sequence, launch_id);
        Ok(json!({
            "ok": true,
            "ready": observation == WorkbenchObservation::Ready,
            "failed": observation == WorkbenchObservation::Failed,
            // 只前进到已检查过的事件，未出现的就绪回执仍可在下一次轮询读到。
            "since_sequence": if observation == WorkbenchObservation::Waiting {
                batch.events.last().map_or(since_sequence, |envelope| envelope.sequence)
            } else {
                since_sequence
            },
            "latest_sequence": batch.latest_sequence,
        }))
    }

    fn ping(&mut self) -> Result<Value, String> {
        self.core.handle(CoreCommand::Ping)?;
        let _ = self.core.handle(CoreCommand::BrowserHello {
            version: env!("CARGO_PKG_VERSION").into(),
            browser: "extension".into(),
        });
        let settings = self.core.popup_settings()?;
        Ok(json!({
            "ok": true,
            "protocol": V7_PROTOCOL_NAME,
            "protocol_version": V7_PROTOCOL_VERSION,
            "version": env!("CARGO_PKG_VERSION"),
            "takeover_enabled": settings.takeover_enabled,
            "takeover_minimum_bytes": settings.takeover_minimum_bytes,
            "quick_download_enabled": settings.quick_download_enabled,
            "speed_limit_enabled": settings.speed_limit_enabled,
            "speed_limit_kib": settings.speed_limit_kib,
            "tvbox_configured": settings.tvbox_configured,
            "recommended_extension_version": RECOMMENDED_EXTENSION_VERSION,
            "minimum_extension_version": MINIMUM_EXTENSION_VERSION,
            "extension_release_url": EXTENSION_RELEASE_URL,
        }))
    }

    fn set_takeover_settings(&mut self, message: &Value) -> Result<Value, String> {
        let current = self.core.popup_settings()?;
        let mut updates = std::collections::BTreeMap::new();
        if let Some(enabled) = message
            .get("enabled")
            .or_else(|| message.get("takeover_enabled"))
            .and_then(Value::as_bool)
        {
            updates.insert("browser_takeover_enabled".into(), json!(enabled));
        }
        if let Some(bytes) = message
            .get("minimum_bytes")
            .or_else(|| message.get("takeover_minimum_bytes"))
            .and_then(Value::as_u64)
        {
            updates.insert("browser_takeover_minimum_bytes".into(), json!(bytes));
        }
        if let Some(quick_download) = message
            .get("quick_download_enabled")
            .or_else(|| message.get("browser_quick_download_enabled"))
            .and_then(Value::as_bool)
        {
            updates.insert(
                "browser_quick_download_enabled".into(),
                json!(quick_download),
            );
        }
        let requested_speed_enabled = message
            .get("speed_limit_enabled")
            .or_else(|| message.get("download_speed_limit_enabled"))
            .and_then(Value::as_bool);
        let requested_speed_kib = message
            .get("speed_limit_kib")
            .or_else(|| message.get("download_speed_limit_kib"))
            .and_then(Value::as_u64);
        match (requested_speed_enabled, requested_speed_kib) {
            (Some(limit_enabled), Some(limit_kib)) => {
                updates.insert("download_speed_limit_enabled".into(), json!(limit_enabled));
                updates.insert("download_speed_limit_kib".into(), json!(limit_kib));
            }
            (Some(limit_enabled), None) => {
                updates.insert("download_speed_limit_enabled".into(), json!(limit_enabled));
                if limit_enabled && current.speed_limit_kib == 0 {
                    updates.insert(
                        "download_speed_limit_kib".into(),
                        json!(DEFAULT_POPUP_SPEED_LIMIT_KIB),
                    );
                }
            }
            (None, Some(limit_kib)) => {
                updates.insert("download_speed_limit_kib".into(), json!(limit_kib));
                updates.insert("download_speed_limit_enabled".into(), json!(limit_kib > 0));
            }
            (None, None) => {}
        }
        let settings = if updates.is_empty() {
            current
        } else {
            self.core.set_settings_batch(updates)?;
            self.core.popup_settings()?
        };
        Ok(json!({
            "ok": true,
            "takeover_enabled": settings.takeover_enabled,
            "takeover_minimum_bytes": settings.takeover_minimum_bytes,
            "quick_download_enabled": settings.quick_download_enabled,
            "speed_limit_enabled": settings.speed_limit_enabled,
            "speed_limit_kib": settings.speed_limit_kib,
            "tvbox_configured": settings.tvbox_configured,
        }))
    }
}

fn handoff_presenter_spawn_need(handoff: &Handoff) -> PresenterSpawnNeed {
    if handoff.status == "pending" {
        PresenterSpawnNeed::RequiredConfirm
    } else if handoff.presentation == "quick_accepted"
        && handoff
            .task_id
            .as_deref()
            .is_some_and(|task_id| !task_id.trim().is_empty())
    {
        PresenterSpawnNeed::BestEffortHud
    } else {
        PresenterSpawnNeed::None
    }
}

fn should_spawn_presenter(core: &HostCore) -> bool {
    #[cfg(test)]
    {
        let _ = core;
        false
    }
    #[cfg(not(test))]
    {
        matches!(core, HostCore::Remote(_))
    }
}

fn spawn_background_presenter() -> Result<(), String> {
    let root = crate::install_root().ok_or_else(|| "找不到主程序安装目录".to_string())?;
    crate::core_spawn::ensure_presenter(&root)
}

fn public_handoff(handoff: &Handoff, task: Option<&TaskSnapshot>) -> Value {
    let already_accepted = handoff.status == "accepted" || handoff.presentation == "quick_accepted";
    let mut value = json!({
        "id": handoff.id,
        "url": handoff.offer.url,
        "filename": handoff.filename,
        "title": handoff.title,
        "mime_type": handoff.mime_type,
        "source_page_url": handoff.offer.source_page_url,
        "resource_kind": resource_kind_name(handoff.offer.resource_kind),
        "owner": handoff.offer.owner,
        "evidence": handoff.offer.evidence,
        "confidence": handoff.offer.confidence,
        "request_method": handoff.offer.request_method,
        "size": handoff.size,
        "status": handoff.status,
        "task_id": handoff.task_id,
        "created_at_ms": handoff.created_at_ms,
        "presented": matches!(handoff.presentation.as_str(), "presented" | "workbench") || already_accepted,
        "presentation": handoff.presentation,
        "presentation_mode": if handoff.presentation == "fallback" { "ui-fallback" } else { "native-rust" },
        "presentation_ok": handoff.presentation != "failed" && handoff.status != "failed",
        "presentation_queued": !already_accepted && matches!(handoff.presentation.as_str(), "queued" | "presenting" | "fallback"),
        "presentable": true,
    });
    if !handoff.offer.audio_url.is_empty() {
        value["audio_url"] = json!(handoff.offer.audio_url);
    }
    if !handoff.offer.resource_key.is_empty() {
        value["resource_key"] = json!(handoff.offer.resource_key);
    }
    if !handoff.request_id.is_empty() {
        value["client_request_id"] = json!(handoff.request_id);
    }
    if let Some(suppression) = &handoff.suppression {
        value["suppression"] = suppression.clone();
    }
    if let Some(task) = task {
        value["task_id"] = json!(task.task_id);
        value["task_status"] = json!(task.status);
        value["task_stage"] = json!(task.stage);
        value["task_downloaded_bytes"] = json!(task.downloaded_bytes);
        value["task_total_bytes"] = json!(task.total_bytes);
        value["task_error_code"] = json!(task.error_code);
    }
    value
}

pub fn run() -> i32 {
    let started = std::time::Instant::now();
    let profile = std::env::var_os("HLS_V7_STARTUP_PROFILE").is_some();
    if profile {
        eprintln!("native_host_startup stage=entry elapsed_us=0");
    }
    // 延迟到首条消息再按策略连接 Core：
    // 1. 宿主进程刚拉起尚未收到消息时，不额外阻塞探测或拉起引擎；
    // 2. 用户点击托盘“退出下载引擎”写下 user-shutdown.marker 后，浏览器心跳 `ping` 与
    //    各类后台状态查询仅走 ExistingOnly，离线时返回 core_unreachable，绝不复活 Core；
    // 3. 首次冷启动或非用户主动退出状态下，`ping` 仍允许冷启动 Core（保持扩展与验收契约）；
    // 4. 显式操作（activate / offer / download / media_push）始终允许冷启动并清除退出标记。
    let mut session: Option<NativeHostSession> = None;
    if profile {
        eprintln!(
            "native_host_startup stage=session_ready elapsed_us={}",
            started.elapsed().as_micros()
        );
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let message = match read_message(&mut input) {
            Ok(Some(message)) => message,
            Ok(None) => return 0,
            Err(error) => {
                let _ = write_response(&mut output, &json!({"ok": false, "error": error}));
                return 1;
            }
        };
        let request_id = message
            .get("__request_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let response = dispatch_session_message(
            &mut session,
            &message,
            |policy| {
                NativeHostSession::open_for_policy(policy, is_explicit_autostart_message(&message))
            },
            |active, msg| active.dispatch(msg),
        );
        let response = attach_request_id(response, request_id);
        if let Err(error) = write_response(&mut output, &response) {
            eprintln!("native messaging write failed: {error}");
            return 1;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoreConnectPolicy {
    ExistingOnly,
    AllowAutostart,
}

fn next_handoff_id() -> String {
    let sequence = NEXT_HANDOFF.fetch_add(1, Ordering::Relaxed);
    format!(
        "handoff-{:x}-{:x}-{sequence:x}",
        std::process::id(),
        unix_time_ms()
    )
}

fn next_credential_ref() -> String {
    let sequence = NEXT_HANDOFF.fetch_add(1, Ordering::Relaxed);
    format!(
        "cred-{:x}-{:x}-{sequence:x}",
        std::process::id(),
        unix_time_ms()
    )
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests;
