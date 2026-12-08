//! 在线字幕只保留内存会话；API Key 经 DPAPI 存入 Core 的凭据库。
use crate::{CoreCoordinator, CredentialVault};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, protocol::WebSocketConfig, Message,
};

const KEY_REF: &str = "subtitle:dashscope";
const PROVIDER_SETTING: &str = "subtitle_provider";
const DASHSCOPE: &str = "dashscope";
const QWENCLOUD: &str = "qwencloud";
const MODEL: &str = "qwen3.5-livetranslate-flash-realtime";
const QWENCLOUD_ENDPOINT: &str = "wss://maas.qwencloudapi.com/api-ws/v1/realtime";
const LANGUAGES: &[&str] = &[
    "zh", "en", "ja", "ko", "fr", "de", "es", "ru", "pt", "it", "ar", "id", "vi", "th",
];

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct SubtitlePreferences {
    enabled: bool,
    source: String,
    target: String,
    offset: f64,
    show_source: bool,
    prefetch: bool,
}

impl Default for SubtitlePreferences {
    fn default() -> Self {
        Self {
            enabled: false,
            source: "auto".into(),
            target: "zh".into(),
            offset: 0.0,
            show_source: true,
            prefetch: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct SubtitleService {
    sessions: Mutex<BTreeMap<String, Session>>,
}

struct Session {
    owner: String,
    input: mpsc::Sender<Input>,
    stop: Arc<Notify>,
    state: Arc<Mutex<State>>,
    audio_source: Option<Value>,
    player_generation: Option<u64>,
    decode_active: Arc<AtomicBool>,
}

struct AudioDecodeSlot(Arc<AtomicBool>);
impl Drop for AudioDecodeSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

enum Input {
    Audio {
        pcm: Vec<u8>,
        position: f64,
        rate: f64,
        epoch: u64,
    },
    Reset(u64),
    Commit {
        start: f64,
        end: f64,
        epoch: u64,
    },
}

struct State {
    status: &'static str,
    error: String,
    epoch: u64,
    sequence: u64,
    events: VecDeque<Value>,
    last_seen: Instant,
}

impl State {
    fn push(&mut self, mut event: Value) {
        self.sequence += 1;
        event["sequence"] = json!(self.sequence);
        event["epoch"] = json!(self.epoch);
        self.events.push_back(event);
        while self.events.len() > 256 {
            self.events.pop_front();
        }
    }
}

impl SubtitleService {
    pub(crate) fn dispatch(
        &self,
        core: &CoreCoordinator,
        request: &Value,
    ) -> Result<Value, String> {
        match string(request, "action") {
            "configuration" => return configuration(core),
            "configure" => {
                let provider = match string(request, "provider") {
                    "" | DASHSCOPE => DASHSCOPE,
                    QWENCLOUD => QWENCLOUD,
                    _ => return Err("不支持的字幕服务提供方".into()),
                };
                let workspace = string(request, "workspace");
                let region = string(request, "region");
                if provider == DASHSCOPE {
                    if !valid_workspace(workspace) {
                        return Err("请填写有效的百炼业务空间 ID".into());
                    }
                    if !matches!(region, "cn-beijing" | "ap-southeast-1") {
                        return Err("不支持的服务地域".into());
                    }
                }
                let key = string(request, "api_key").trim();
                if key.len() > 4096 || key.contains(['\r', '\n']) {
                    return Err("API Key 格式无效".into());
                }
                let preferences = request
                    .get("preferences")
                    .map(|value| {
                        let preferences: SubtitlePreferences =
                            serde_json::from_value(value.clone())
                                .map_err(|_| "字幕选项格式无效")?;
                        if (preferences.source != "auto"
                            && !LANGUAGES.contains(&preferences.source.as_str()))
                            || !LANGUAGES.contains(&preferences.target.as_str())
                        {
                            return Err("字幕语种不受支持");
                        }
                        if !preferences.offset.is_finite() || preferences.offset.abs() > 30.0 {
                            return Err("字幕偏移必须在 -30 到 30 秒之间");
                        }
                        serde_json::to_value(preferences).map_err(|_| "字幕选项格式无效")
                    })
                    .transpose()?;
                let protected = if key.is_empty() {
                    None
                } else {
                    Some(CredentialVault.protect(key)?)
                };
                // 设置和凭据共用一个 SQLite 事务，失败时不会留下半保存配置。
                let mut locked = core.lock()?;
                let write = if request.get("clear_key").and_then(Value::as_bool) == Some(true) {
                    Some(crate::store::CredentialWrite::Delete {
                        credential_ref: KEY_REF,
                    })
                } else {
                    protected
                        .as_ref()
                        .map(|blob| crate::store::CredentialWrite::Store {
                            credential_ref: KEY_REF,
                            protected_blob: blob,
                            kind: "subtitle_api_key",
                        })
                };
                let mut settings = json!({"provider": provider});
                let previous: Value =
                    serde_json::from_str(&locked.store().setting_string(PROVIDER_SETTING, "{}")?)
                        .map_err(|_| "字幕配置损坏")?;
                if let Some(preferences) =
                    preferences.or_else(|| previous.get("preferences").cloned())
                {
                    settings["preferences"] = preferences;
                }
                if provider == DASHSCOPE {
                    settings["workspace"] = json!(workspace);
                    settings["region"] = json!(region);
                }
                locked.store_mut().apply_credential_with_settings(
                    write,
                    &BTreeMap::from([(PROVIDER_SETTING.into(), json!(settings.to_string()))]),
                )?;
                drop(locked);
                self.stop_all();
                return configuration(core);
            }
            _ => {}
        }
        let id = string(request, "session_id");
        let owner = string(request, "owner");
        if id.is_empty() || id.len() > 160 || owner.is_empty() || owner.len() > 160 {
            return Err("字幕会话身份无效".into());
        }
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if string(request, "action") == "start" {
            sessions.retain(|_, s| {
                !matches!(
                    s.state.lock().unwrap_or_else(|e| e.into_inner()).status,
                    "stopped" | "failed"
                )
            });
            if sessions.contains_key(id) {
                return Err("字幕会话已存在".into());
            }
            let active_count = sessions
                .values()
                .filter(|s| {
                    !matches!(
                        s.state.lock().unwrap_or_else(|e| e.into_inner()).status,
                        "stopping" | "stopped" | "failed"
                    )
                })
                .count();
            if active_count >= 4 {
                return Err("最多同时翻译四个网页，请先停止其他会话".into());
            }
            if sessions.len() >= 12 {
                return Err("字幕会话正在收尾过多，请稍后重试".into());
            }
            let source = string(request, "source");
            let target = string(request, "target");
            if source != "auto" && !LANGUAGES.contains(&source) || !LANGUAGES.contains(&target) {
                return Err("字幕语种不受支持".into());
            }
            let config = configuration(core)?;
            let provider = string(&config, "provider");
            let workspace = string(&config, "workspace");
            if provider == DASHSCOPE && workspace.is_empty() {
                return Err("请先在主程序“设置 → 字幕翻译”中配置百炼业务空间和 API Key".into());
            }
            let key = core
                .load_credential(KEY_REF)?
                .ok_or("请先在主程序“设置 → 字幕翻译”中配置 API Key")?;
            let key = CredentialVault.unprotect(&key)?;
            if key.is_empty() {
                return Err("请先在主程序“设置 → 字幕翻译”中配置 API Key".into());
            }
            let endpoint = realtime_endpoint(provider, workspace, string(&config, "region"))?;
            let epoch = request.get("epoch").and_then(Value::as_u64).unwrap_or(0);
            let audio_source = request
                .get("audio_source")
                .filter(|v| v.is_object())
                .cloned();
            if let Some(source) = &audio_source {
                crate::subtitle_audio_source::validate(source)?;
            }
            let player_generation = request
                .get("player_generation")
                .map(|value| value.as_u64().ok_or("播放器会话代数无效"))
                .transpose()?;
            if let Some(generation) = player_generation {
                if audio_source.is_some() {
                    return Err("播放器字幕不能指定外部音轨".into());
                }
                core.validate_subtitle_player(generation)?;
            }
            let (ws_proxy, _) = core.resolved_url_proxy(&endpoint)?;
            let manual = audio_source.is_some() || player_generation.is_some();
            let state = Arc::new(Mutex::new(State {
                status: "connecting",
                error: String::new(),
                epoch,
                sequence: 0,
                events: VecDeque::new(),
                last_seen: Instant::now(),
            }));
            let (input, receiver) = mpsc::channel(16);
            let stop = Arc::new(Notify::new());
            sessions.insert(
                id.into(),
                Session {
                    owner: owner.into(),
                    input,
                    stop: stop.clone(),
                    state: state.clone(),
                    audio_source,
                    player_generation,
                    decode_active: Arc::new(AtomicBool::new(false)),
                },
            );
            let source = source.to_string();
            let target = target.to_string();
            std::thread::spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "无法启动字幕连接".to_string())
                    .and_then(|runtime| {
                        runtime.block_on(run(
                            &endpoint,
                            &key,
                            &ws_proxy,
                            &source,
                            &target,
                            receiver,
                            stop,
                            state.clone(),
                            manual,
                        ))
                    });
                let mut locked = state.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok(()) => locked.status = "stopped",
                    Err(error) => {
                        locked.status = "failed";
                        locked.error = error;
                    }
                }
            });
            return Ok(json!({"ok": true, "status": "connecting"}));
        }
        let Some(session) = sessions.get(id) else {
            return if string(request, "action") == "stop" {
                Ok(json!({"ok": true, "status": "stopped"}))
            } else {
                Err("字幕会话已结束，请重新开始".into())
            };
        };
        if session.owner != owner {
            return Err("字幕会话不属于当前插件".into());
        }
        let action = string(request, "action");
        {
            let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(action, "commit" | "audio" | "prepare_audio")
                && request["epoch"].as_u64() != Some(state.epoch)
            {
                return Err("字幕音频请求已过期".into());
            }
            state.last_seen = Instant::now();
            if matches!(action, "prepare_audio" | "commit" | "audio" | "reset")
                && matches!(state.status, "stopping" | "stopped" | "failed")
            {
                return Err("字幕会话已停止，请重新开始".into());
            }
        }
        match action {
            "prepare_audio" => {
                let source = session.audio_source.clone();
                let player_generation = session.player_generation;
                if source.is_none() && player_generation.is_none() {
                    return Err("当前会话使用播放器实时采集".into());
                }
                let position = request["position"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or("音轨预取时间无效")?;
                let seconds = request["duration"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v > 0.0 && *v <= 12.0)
                    .ok_or("音轨预取窗口必须在 12 秒以内")?;
                let epoch = request["epoch"].as_u64().ok_or("字幕时间轴无效")?;

                session
                    .decode_active
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .map_err(|_| "当前字幕会话正在解码音频")?;
                let _decode = AudioDecodeSlot(session.decode_active.clone());
                let state = session.state.clone();
                drop(sessions);
                let cancelled = || {
                    let state = state.lock().unwrap_or_else(|e| e.into_inner());
                    state.epoch != epoch
                        || matches!(state.status, "stopping" | "stopped" | "failed")
                        || state.last_seen.elapsed() > Duration::from_secs(35)
                };
                if let Some(generation) = player_generation {
                    core.player_subtitle_audio(generation, position, seconds, cancelled)
                } else if let Some(source) = source.as_ref() {
                    let target_url = source["url"].as_str().unwrap_or("");
                    let (audio_proxy, proxy_bypass) = core.resolved_url_proxy(target_url)?;
                    crate::subtitle_audio_source::decode_with_proxy(
                        source,
                        position,
                        seconds,
                        &audio_proxy,
                        &proxy_bypass,
                        cancelled,
                    )
                } else {
                    Err("当前会话使用播放器实时采集".into())
                }
            }
            "commit" => {
                if session.audio_source.is_none() && session.player_generation.is_none() {
                    return Err("实时采集由服务端断句".into());
                }
                let start = request["start"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or("字幕窗口起点无效")?;
                let end = request["end"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v > start && *v <= start + 12.01)
                    .ok_or("字幕窗口终点无效")?;
                let epoch = request["epoch"].as_u64().ok_or("字幕时间轴无效")?;
                session
                    .input
                    .try_send(Input::Commit { start, end, epoch })
                    .map_err(|_| "字幕提交队列繁忙")?;
                Ok(json!({"ok": true}))
            }
            "audio" => {
                let audio = string(request, "audio");
                if audio.len() > 43_000 {
                    return Err("字幕音频块过大".into());
                }
                let pcm = STANDARD.decode(audio).map_err(|_| "字幕音频编码无效")?;
                if pcm.is_empty() || pcm.len() % 2 != 0 || pcm.len() > 32_000 {
                    return Err("字幕音频必须是 16kHz 单声道 PCM16".into());
                }
                let position = request
                    .get("position")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or("字幕时间无效")?;
                let rate = request
                    .get("rate")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0 && *v <= 16.0)
                    .ok_or("播放速率无效")?;
                let epoch = request
                    .get("epoch")
                    .and_then(Value::as_u64)
                    .ok_or("字幕时间轴无效")?;
                session
                    .input
                    .try_send(Input::Audio {
                        pcm,
                        position,
                        rate,
                        epoch,
                    })
                    .map_err(|_| "字幕音频发送拥堵或连接已关闭，请重试")?;
                Ok(json!({"ok": true}))
            }
            "reset" => {
                let epoch = request
                    .get("epoch")
                    .and_then(Value::as_u64)
                    .ok_or("字幕时间轴无效")?;
                let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                if epoch <= state.epoch || matches!(state.status, "failed" | "stopped" | "stopping")
                {
                    return Err("字幕重置请求已过期".into());
                }
                session
                    .input
                    .try_send(Input::Reset(epoch))
                    .map_err(|_| "无法重置字幕连接")?;
                state.events.clear();
                state.epoch = epoch;
                state.status = "connecting";
                Ok(json!({"ok": true}))
            }
            "poll" => {
                let after = request
                    .get("after_sequence")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                // Chromium 的 Native Messaging 单条返回上限为 1 MiB。
                let events = state
                    .events
                    .iter()
                    .filter(|e| e["sequence"].as_u64().unwrap_or(0) > after)
                    // JSON control-character escapes can use six bytes per cue character.
                    .take(36)
                    .collect::<Vec<_>>();
                let delivered = events
                    .last()
                    .and_then(|e| e["sequence"].as_u64())
                    .unwrap_or(state.sequence);
                Ok(
                    json!({"ok": true, "status": state.status, "error": state.error,
                    "epoch": state.epoch, "latest_sequence": delivered, "events": events }),
                )
            }
            "stop" => {
                let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                if !matches!(state.status, "stopped" | "failed") {
                    state.status = "stopping";
                    session.stop.notify_one();
                }
                Ok(json!({"ok": true, "status": state.status}))
            }
            _ => Err("不支持的字幕操作".into()),
        }
    }

    pub(crate) fn stop_all(&self) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        for (_, session) in std::mem::take(&mut *sessions) {
            let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(state.status, "stopped" | "failed") {
                state.status = "stopping";
                session.stop.notify_one();
            }
        }
    }
}

fn configuration(core: &CoreCoordinator) -> Result<Value, String> {
    let locked = core.lock()?;
    let raw = locked.store().setting_string(PROVIDER_SETTING, "{}")?;
    let value: Value = serde_json::from_str(&raw).map_err(|_| "字幕配置损坏")?;
    let provider = match string(&value, "provider") {
        "" | DASHSCOPE => DASHSCOPE,
        QWENCLOUD => QWENCLOUD,
        _ => return Err("字幕配置损坏".into()),
    };
    Ok(
        json!({"ok": true, "provider": provider, "workspace": string(&value, "workspace"),
        "region": value.get("region").and_then(Value::as_str).unwrap_or("cn-beijing"),
        "preferences": value.get("preferences"),
        "has_key": locked.store().load_credential(KEY_REF)?.is_some() }),
    )
}

fn valid_workspace(workspace: &str) -> bool {
    !workspace.is_empty()
        && workspace.len() <= 63
        && !workspace.starts_with('-')
        && !workspace.ends_with('-')
        && workspace
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn realtime_endpoint(provider: &str, workspace: &str, region: &str) -> Result<String, String> {
    let base = match provider {
        DASHSCOPE
            if valid_workspace(workspace) && matches!(region, "cn-beijing" | "ap-southeast-1") =>
        {
            format!("wss://{workspace}.{region}.maas.aliyuncs.com/api-ws/v1/realtime")
        }
        QWENCLOUD => QWENCLOUD_ENDPOINT.into(),
        _ => return Err("字幕服务配置无效".into()),
    };
    Ok(format!("{base}?model={MODEL}"))
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn setup(source: &str, target: &str) -> Value {
    let mut transcription = json!({"model": "qwen3-asr-flash-realtime"});
    if source != "auto" {
        transcription["language"] = json!(source);
    }
    json!({"event_id": "hls_setup", "type": "session.update", "session": {
        "modalities": ["text"], "sample_rate": 16_000, "input_audio_format": "pcm",
        "input_audio_transcription": transcription, "translation": {"language": target}
    }})
}

struct AudioMark {
    start_ms: f64,
    end_ms: f64,
    position: f64,
    rate: f64,
}

#[derive(Default)]
struct SubtitleItem {
    previous: Option<String>,
    start: Option<f64>,
    end: Option<f64>,
    window: Option<(f64, f64)>,
}

#[derive(Default)]
struct Decoder {
    marks: VecDeque<AudioMark>,
    audio_ms: f64,
    items: BTreeMap<String, SubtitleItem>,
    item_order: VecDeque<String>,
    // 提前模式一次只提交一个窗口；只有对应 response.done 后才能推进就绪范围。
    pending_window: Option<(f64, f64)>,

    response_id: String,
    uncommitted: Option<(f64, f64)>,
    manual: bool,
}

impl Decoder {
    fn manual_audio(&mut self, bytes: usize, position: f64, rate: f64) -> Result<(), String> {
        if self.pending_window.is_some()
            || rate != 1.0
            || self
                .uncommitted
                .is_some_and(|(_, end)| (position - end).abs() > 0.001)
        {
            return Err("提前音频时间轴不连续或上一窗口尚未完成".into());
        }
        let start = self.uncommitted.map_or(position, |v| v.0);
        self.uncommitted = Some((start, position + bytes as f64 / 32000.0));
        self.audio(bytes, position, rate);
        Ok(())
    }

    fn commit_window(&mut self, start: f64, end: f64) -> Result<(), String> {
        if self.pending_window.is_some()
            || !self
                .uncommitted
                .is_some_and(|(s, e)| (s - start).abs() < 0.001 && (e - end).abs() < 0.001)
        {
            return Err("字幕提交范围与实际音频不一致".into());
        }
        self.uncommitted = None;
        self.pending_window = Some((start, end));
        Ok(())
    }
    fn audio(&mut self, bytes: usize, position: f64, rate: f64) {
        let duration_ms = bytes as f64 / 32.0;
        self.marks.push_back(AudioMark {
            start_ms: self.audio_ms,
            end_ms: self.audio_ms + duration_ms,
            position,
            rate,
        });
        self.audio_ms += duration_ms;
        while self.marks.len() > 1200 {
            self.marks.pop_front();
        }
    }

    fn position(&self, audio_ms: f64) -> Option<f64> {
        let mark = self.marks.iter().rev().find(|m| m.start_ms <= audio_ms)?;
        Some(
            mark.position
                + (audio_ms.min(mark.end_ms) - mark.start_ms).max(0.0) / 1000.0 * mark.rate,
        )
    }

    fn item(&mut self, id: &str) -> &mut SubtitleItem {
        if !self.items.contains_key(id) {
            if self.item_order.len() == 512 {
                if let Some(oldest) = self.item_order.pop_front() {
                    self.items.remove(&oldest);
                }
            }
            self.item_order.push_back(id.into());
        }
        self.items.entry(id.into()).or_default()
    }

    fn decode(&mut self, event: &Value) -> Option<Value> {
        let kind = string(event, "type");
        let id = event
            .get("item_id")
            .and_then(Value::as_str)
            .or_else(|| event.pointer("/item/id").and_then(Value::as_str))
            .unwrap_or("");
        if id.is_empty() || id.len() > 160 {
            return None;
        }
        // QwenCloud 手动提交实测不会创建 user 项，音频项 ID 由 committed 确认。
        if self.manual && kind == "input_audio_buffer.committed" {
            if let Some(window) = self.pending_window {
                self.item(id).window = Some(window);
            }
        }
        if kind == "conversation.item.created" {
            if self.manual && event.pointer("/item/role").and_then(Value::as_str) == Some("user") {
                if let Some(window) = self.pending_window {
                    self.item(id).window = Some(window);
                }
            }
            if let Some(previous) = event.get("previous_item_id").and_then(Value::as_str) {
                if previous.len() <= 160
                    && event.pointer("/item/role").and_then(Value::as_str) == Some("assistant")
                {
                    self.item(id).previous = Some(previous.into());
                }
            }
        }
        if kind == "input_audio_buffer.speech_started" {
            if let Some(position) = event
                .get("audio_start_ms")
                .and_then(Value::as_f64)
                .and_then(|t| self.position(t))
            {
                self.item(id).start = Some(position);
            }
        }
        if kind == "input_audio_buffer.speech_stopped" {
            if let Some(position) = event
                .get("audio_end_ms")
                .and_then(Value::as_f64)
                .and_then(|t| self.position(t))
            {
                self.item(id).end = Some(position);
            }
        }
        let source = kind.starts_with("conversation.item.input_audio_transcription.");
        let translation =
            kind.starts_with("response.text.") || kind.starts_with("response.audio_transcript.");
        if !source && !translation {
            return None;
        }
        if !kind.ends_with(".text") && !kind.ends_with(".done") && !kind.ends_with(".completed") {
            return None;
        }
        // 服务端响应项通过 previous_item_id 指向原语音，不能按两个 final 的到达顺序配对。
        let utterance = if source {
            id
        } else {
            self.items
                .get(id)
                .and_then(|item| item.previous.as_deref())
                .unwrap_or(id)
        }
        .to_string();
        let item = self.items.get(&utterance);
        let window = if self.manual {
            Some(item?.window?)
        } else {
            None
        };
        let utterance = if let Some((start, _)) = window {
            format!("window-{start:.6}")
        } else {
            utterance
        };
        if utterance.is_empty() {
            return None;
        }
        if utterance.len() > 160 {
            return None;
        }
        let final_text = kind.ends_with(".done") || kind.ends_with(".completed");
        let text = event
            .get("text")
            .or_else(|| event.get("transcript"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let text = if final_text {
            text.to_string()
        } else {
            format!("{}{}", text, string(event, "stash"))
        };
        let start = item
            .and_then(|item| item.start)
            .or_else(|| window.map(|v| v.0))
            .or_else(|| self.marks.back().map(|m| m.position))
            .unwrap_or(0.0);
        let end = item
            .and_then(|item| item.end)
            .or_else(|| window.map(|v| v.1))
            .unwrap_or(start + 5.0)
            .max(start + 0.5);

        Some(
            json!({"type": "cue", "id": utterance, "role": if source { "source" } else { "translation" },
            "text": text.chars().take(4096).collect::<String>(), "final": final_text,
            "start": start, "end": end, "language": event.get("language").and_then(Value::as_str).map(|s| s.chars().take(16).collect::<String>()) }),
        )
    }
}

async fn connect_subtitle_websocket(
    endpoint: &str,
    key: &str,
    proxy: &str,
    state: &Arc<Mutex<State>>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    let mut request = endpoint
        .into_client_request()
        .map_err(|_| "字幕服务地址无效".to_string())?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {key}")
            .parse()
            .map_err(|_| "API Key 格式无效".to_string())?,
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(128 * 1024))
        .max_frame_size(Some(128 * 1024));
    let check_cancelled = || {
        let locked = state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(locked.status, "stopped" | "stopping") {
            Err("字幕会话已停止".into())
        } else {
            Ok(())
        }
    };
    let tunnel = crate::proxy_tunnel::Proxy::resolve(proxy, endpoint, check_cancelled)?;
    if let Some(proxy_cfg) = tunnel {
        let uri = request.uri();
        let raw_host = uri.host().ok_or("字幕服务地址缺少主机名")?;
        let host = raw_host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(raw_host)
            .to_string();
        let port = uri.port_u16().unwrap_or_else(|| {
            if uri
                .scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("wss"))
            {
                443
            } else {
                80
            }
        });
        let tcp = proxy_cfg.connect(&host, port, check_cancelled).await?;
        let (socket, _) =
            tokio_tungstenite::client_async_tls_with_config(request, tcp, Some(config), None)
                .await
                .map_err(|_| "字幕服务连接失败，请检查服务配置、API Key 和网络".to_string())?;
        Ok(socket)
    } else {
        let (socket, _) =
            tokio_tungstenite::connect_async_with_config(request, Some(config), false)
                .await
                .map_err(|_| "字幕服务连接失败，请检查服务配置、API Key 和网络".to_string())?;
        Ok(socket)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    endpoint: &str,
    key: &str,
    proxy: &str,
    source: &str,
    target: &str,
    mut input: mpsc::Receiver<Input>,
    stop: Arc<Notify>,
    state: Arc<Mutex<State>>,
    manual: bool,
) -> Result<(), String> {
    let mut epoch = state.lock().unwrap_or_else(|e| e.into_inner()).epoch;
    'connection: loop {
        {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(state.status, "stopped" | "stopping") {
                return Ok(());
            }
            state.status = "connecting";
        }
        let connect = connect_subtitle_websocket(endpoint, key, proxy, &state);
        let connected = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(15), connect) => result,
            _ = stop.notified() => return Ok(()),
        };
        let mut socket = connected.map_err(|_| "字幕连接超时，请检查网络")??;
        let mut configuration = setup(source, target);
        if manual {
            configuration["session"]["turn_detection"] = Value::Null;
        }
        send(&mut socket, configuration).await?;
        let ready_result = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(8), async {
            while let Some(frame) = socket.next().await {
                match frame.map_err(|_| "字幕连接中断")? {
                    Message::Text(text) => {
                        let event: Value =
                            serde_json::from_str(&text).map_err(|_| "字幕服务返回无效数据")?;
                        if string(&event, "type") == "session.updated" {
                            return Ok::<_, String>(());
                        }
                        if string(&event, "type") == "error" {
                            return Err(
                                "字幕服务拒绝会话配置，请检查 API Key、模型权限和语种".into()
                            );
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            Err("字幕服务在初始化时断开".into())
            }) => result,
            _ = stop.notified() => { let _ = socket.close(None).await; return Ok(()) },
        };
        let ready = ready_result.map_err(|_| "字幕服务初始化超时")?;
        ready?;
        if state.lock().unwrap_or_else(|e| e.into_inner()).status == "stopped" {
            let _ = socket.close(None).await;
            return Ok(());
        }
        {
            let mut session_state = state.lock().unwrap_or_else(|e| e.into_inner());
            if session_state.status != "stopping" {
                session_state.status = "running";
            }
        }
        let mut decoder = Decoder {
            manual,
            ..Decoder::default()
        };
        let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
        let mut last_received = Instant::now();
        loop {
            if state.lock().unwrap_or_else(|e| e.into_inner()).status == "stopping"
                && input.is_empty()
            {
                // 预取尾部是尚未提交的未来音频；停止时丢弃，避免结束会话又生成一个无时间范围的响应。
                if manual && decoder.uncommitted.take().is_some() {
                    send(&mut socket, json!({"type": "input_audio_buffer.clear"})).await?;
                }
                send(&mut socket, json!({"type": "session.finish"})).await?;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let frame = socket
                            .next()
                            .await
                            .ok_or("字幕服务在结束会话时断开")?
                            .map_err(|_| "字幕连接中断")?;
                        let Message::Text(text) = frame else { continue };
                        let event: Value =
                            serde_json::from_str(&text).map_err(|_| "字幕服务返回无效数据")?;
                        if string(&event, "type") == "session.finished" {
                            return Ok::<_, String>(());
                        }
                        accept_event(&event, &mut decoder, &state, epoch)?;
                    }
                })
                .await
                .map_err(|_| "字幕结束处理超时")??;
                let _ = socket.close(None).await;
                return Ok(());
            }
            tokio::select! {
                message = input.recv() => match message {
                    Some(Input::Audio { pcm, position, rate, epoch: audio_epoch }) => {
                        if state.lock().unwrap_or_else(|e| e.into_inner()).status == "stopped" { let _ = socket.close(None).await; return Ok(()); }
                        if audio_epoch != epoch { continue; }
                        if manual { decoder.manual_audio(pcm.len(), position, rate)?; }
                        else { decoder.audio(pcm.len(), position, rate); }
                        send(&mut socket, json!({"type": "input_audio_buffer.append", "audio": STANDARD.encode(pcm)})).await?;
                    }
                    Some(Input::Reset(next)) => {
                        epoch = next;
                        let _ = socket.close(None).await;
                        continue 'connection;
                    }
                    Some(Input::Commit { start, end, epoch: commit_epoch }) => {
                        if commit_epoch != epoch { continue; }
                        decoder.commit_window(start, end)?;
                        send(&mut socket, json!({"type": "input_audio_buffer.commit"})).await?;
                    }
                    None => return Ok(()),
                },
                _ = stop.notified() => {},
                frame = socket.next() => {
                    let frame = frame.ok_or("字幕连接已关闭，请重新开始")?.map_err(|_| "字幕连接中断，请重新开始")?;
                    last_received = Instant::now();
                    match frame {
                        Message::Text(text) => {
                            let event: Value = serde_json::from_str(&text).map_err(|_| "字幕服务返回无效数据")?;
                            accept_event(&event, &mut decoder, &state, epoch)?;
                        }
                        Message::Close(_) => return Err("字幕服务已断开，请重新开始".into()),
                        _ => {}
                    }
                },
                _ = heartbeat.tick() => {
                    if state.lock().unwrap_or_else(|e| e.into_inner()).last_seen.elapsed() > Duration::from_secs(35) { return Ok(()); }
                    if last_received.elapsed() > Duration::from_secs(30) { return Err("字幕连接无响应，请重新开始".into()); }
                    tokio::time::timeout(Duration::from_secs(5), socket.send(Message::Ping(Vec::new().into())))
                        .await.map_err(|_| "字幕心跳超时")?.map_err(|_| "字幕连接中断")?;
                }
            }
        }
    }
}

fn accept_event(
    event: &Value,
    decoder: &mut Decoder,
    state: &Arc<Mutex<State>>,
    epoch: u64,
) -> Result<(), String> {
    let kind = string(event, "type");
    if kind == "error" || kind.ends_with(".failed") {
        return Err("字幕服务处理失败，请检查额度、模型权限和输入音频".into());
    }
    // 服务端在收到流式音频后即可创建响应，不会等客户端提交整个窗口。
    if decoder.manual
        && kind == "response.created"
        && (decoder.pending_window.is_some() || decoder.uncommitted.is_some())
    {
        decoder.response_id = event
            .pointer("/response/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into();
    }
    if let Some(cue) = decoder.decode(event) {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.epoch == epoch {
            state.push(cue);
        }
    }
    if decoder.manual && kind == "response.done" {
        if decoder.response_id.is_empty()
            || event.pointer("/response/id").and_then(Value::as_str)
                != Some(decoder.response_id.as_str())
        {
            return Err("字幕服务响应无法对应当前音频窗口".into());
        }
        if event.pointer("/response/status").and_then(Value::as_str) != Some("completed") {
            return Err("字幕窗口翻译未完成，请重新开始".into());
        }
        if let Some((start, end)) = decoder.pending_window {
            // 最终响应内的文本也是有效结果，不能依赖流式 text.done 一定先到达。
            let text = event
                .pointer("/response/output")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item["content"].as_array())
                .flatten()
                .filter_map(|part| {
                    part["text"]
                        .as_str()
                        .or_else(|| part["transcript"].as_str())
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            if state.epoch == epoch {
                if !text.is_empty() {
                    state.push(json!({"type":"cue", "id":format!("window-{start:.6}"),
                    "role":"translation", "text":text.chars().take(4096).collect::<String>(),
                    "final":true, "start":start, "end":end}));
                }
                state.push(json!({"type": "ready", "start": start, "end": end}));
            }
            decoder.pending_window = None;
            decoder.response_id.clear();
        }
    }
    Ok(())
}

async fn send<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    message: Value,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(
        Duration::from_secs(5),
        socket.send(Message::Text(message.to_string().into())),
    )
    .await
    .map_err(|_| "字幕音频发送超时")?
    .map_err(|_| "字幕音频发送失败".to_string())
}

#[cfg(test)]
mod tests;
