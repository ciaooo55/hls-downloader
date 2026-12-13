//! Durable command boundary shared by the UI and protocol front-ends.

use crate::url_credentials::redact_urls;
use crate::{
    AvScanStatus, CoreCommand, CoreRuntime, CoreStore, EventEnvelope, MirrorStatus, TaskFailure,
    TaskSnapshot, TaskSpec,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenterWakeMode {
    BackgroundToast,
    Workbench,
}

#[derive(Default)]
struct PendingPresenterQueue {
    ui_shows: VecDeque<(String, Instant)>,
    clipboard_offers: VecDeque<(Vec<String>, Instant)>,
    undelivered_power_action: bool,
    check_disk_install_result: bool,
    #[cfg(test)]
    queued_install_results: VecDeque<crate::CoreEvent>,
}

pub(crate) enum QuickHandoffPolicy {
    Disabled,
    Prepared(Box<TaskSpec>, String),
}

pub struct PresenterBridge {
    subscribers: AtomicUsize,
    ui_subscribers: AtomicUsize,
    pending: Mutex<PendingPresenterQueue>,
    #[allow(clippy::type_complexity)]
    waker: Mutex<Option<Arc<dyn Fn(PresenterWakeMode) + Send + Sync>>>,
}

impl PresenterBridge {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            subscribers: AtomicUsize::new(0),
            ui_subscribers: AtomicUsize::new(0),
            pending: Mutex::new(PendingPresenterQueue::default()),
            waker: Mutex::new(None),
        })
    }

    pub(crate) fn enter_subscriber(self: &Arc<Self>, is_ui: bool) -> PresenterSubscriberGuard {
        self.subscribers.fetch_add(1, Ordering::AcqRel);
        if is_ui {
            self.ui_subscribers.fetch_add(1, Ordering::AcqRel);
        }
        PresenterSubscriberGuard {
            bridge: Arc::clone(self),
            is_ui,
        }
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        self.subscribers.load(Ordering::Acquire) > 0
    }

    pub(crate) fn has_ui_subscribers(&self) -> bool {
        self.ui_subscribers.load(Ordering::Acquire) > 0
    }

    pub(crate) fn set_waker(&self, waker: Option<Arc<dyn Fn(PresenterWakeMode) + Send + Sync>>) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = waker;
        }
    }

    pub(crate) fn wake(&self, mode: PresenterWakeMode) {
        let waker = self.waker.lock().ok().and_then(|guard| guard.clone());
        if let Some(waker) = waker {
            waker(mode);
        }
    }

    pub(crate) fn queue_ui_show(&self, surface: &str, ttl: Duration) {
        let now = Instant::now();
        if let Ok(mut guard) = self.pending.lock() {
            guard.ui_shows.retain(|(_, expires)| *expires > now);
            if guard
                .ui_shows
                .back()
                .is_none_or(|(queued, _)| queued != surface)
            {
                guard.ui_shows.push_back((surface.to_string(), now + ttl));
            }
        }
    }

    pub(crate) fn queue_clipboard_offer(&self, urls: Vec<String>, ttl: Duration) {
        if urls.is_empty() {
            return;
        }
        let now = Instant::now();
        if let Ok(mut guard) = self.pending.lock() {
            guard.clipboard_offers.retain(|(_, expires)| *expires > now);
            if guard
                .clipboard_offers
                .back()
                .is_none_or(|(queued, _)| *queued != urls)
            {
                guard.clipboard_offers.push_back((urls, now + ttl));
            }
        }
    }

    pub(crate) fn mark_power_action_pending(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.undelivered_power_action = true;
        }
    }

    pub(crate) fn mark_install_result_pending(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.check_disk_install_result = true;
        }
    }

    pub(crate) fn has_install_result_pending(&self) -> bool {
        self.pending.lock().is_ok_and(|guard| {
            #[cfg(test)]
            if !guard.queued_install_results.is_empty() {
                return true;
            }
            guard.check_disk_install_result
        })
    }

    #[cfg(test)]
    pub(crate) fn queue_install_result(&self, event: crate::CoreEvent) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.queued_install_results.push_back(event);
        }
    }

    pub(crate) fn take_ready_events(&self) -> Vec<crate::CoreEvent> {
        let now = Instant::now();
        let (mut ready, check_disk) = {
            let Ok(mut guard) = self.pending.lock() else {
                return Vec::new();
            };
            let mut ready = Vec::new();
            let check_disk = std::mem::replace(&mut guard.check_disk_install_result, false);
            #[cfg(test)]
            while let Some(event) = guard.queued_install_results.pop_front() {
                ready.push(event);
            }
            if guard.undelivered_power_action {
                guard.undelivered_power_action = false;
                if let Some((action, title, delay_seconds)) = crate::power_action::pending_details()
                {
                    ready.push(crate::CoreEvent::PowerActionPending {
                        action,
                        title,
                        delay_seconds,
                    });
                }
            }
            while let Some((urls, expires)) = guard.clipboard_offers.pop_front() {
                if expires > now {
                    ready.push(crate::CoreEvent::ClipboardOffer { urls });
                }
            }
            while let Some((surface, expires)) = guard.ui_shows.pop_front() {
                if expires > now {
                    ready.push(crate::CoreEvent::UiShow { surface });
                }
            }
            (ready, check_disk)
        };
        if check_disk {
            if let Ok(Some(result)) = crate::updater::take_install_result() {
                ready.insert(
                    0,
                    crate::CoreEvent::UpdateInstallResult {
                        latest: result.version,
                        status: result.status,
                        exit_code: result.exit_code,
                        message: result.message,
                        install_log: result.install_log,
                    },
                );
            }
        }
        ready
    }
}

pub(crate) struct PresenterSubscriberGuard {
    bridge: Arc<PresenterBridge>,
    is_ui: bool,
}

impl Drop for PresenterSubscriberGuard {
    fn drop(&mut self) {
        if self.is_ui {
            self.bridge.ui_subscribers.fetch_sub(1, Ordering::AcqRel);
        }
        self.bridge.subscribers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Active-progress snapshots of one task reach SQLite at most this often; a
/// status or stage change is always written at once.
pub(crate) const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_secs(5);
/// Event sequences handed out without a SQLite write are covered by a
/// reserved checkpoint, so a restart after a crash never reuses a sequence a
/// subscriber may already have seen.
const VOLATILE_SEQUENCE_RESERVE: u64 = 1024;

#[derive(Debug, Clone)]
struct PersistedProgress {
    status: String,
    stage: String,
    at: Instant,
}

pub struct PersistentCore {
    runtime: CoreRuntime,
    store: CoreStore,
    event_notify: Arc<(Mutex<u64>, Condvar)>,
    /// Last snapshot state written to SQLite per task.
    persisted_progress: HashMap<String, PersistedProgress>,
    /// Tasks whose in-memory snapshot is newer than their SQLite row.
    volatile_tasks: BTreeSet<String>,
    /// Highest sequence covered by the persisted event checkpoint.
    reserved_sequence: u64,
    /// Off-lock writer for periodic same-state progress rows (file-backed
    /// stores only; see `progress_writer`).
    progress_writer: Option<crate::progress_writer::ProgressWriter>,
    /// Per-queue task IDs that failed or were canceled during the current active
    /// batch (reset when the queue starts a fresh run from idle). Historical
    /// failed/canceled tasks loaded from disk are never placed here.
    batch_disrupted: BTreeMap<String, BTreeSet<String>>,
    presenter_bridge: Arc<PresenterBridge>,
}

impl PersistentCore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        Self::from_store(CoreStore::open(path)?)
    }

    pub fn in_memory() -> Result<Self, String> {
        Self::from_store(CoreStore::in_memory()?)
    }

    pub(crate) fn presenter_bridge(&self) -> Arc<PresenterBridge> {
        Arc::clone(&self.presenter_bridge)
    }

    pub(crate) fn offer_eligible_for_quick_accept(offer: &crate::ResourceOffer) -> bool {
        let url = offer.url.trim();
        if url.is_empty() {
            return false;
        }
        if let Some(local) = offer.local_source_path.as_deref() {
            offer.resource_kind == crate::ResourceKind::File
                && !local.trim().is_empty()
                && hls_client::request_validation::validate_local_source_path(
                    url,
                    local,
                    (offer.size > 0).then_some(offer.size),
                )
                .is_ok()
        } else {
            crate::http_engine::remote_resource_url_allowed(url)
                && (offer.audio_url.trim().is_empty()
                    || (crate::http_engine::remote_resource_url_allowed(offer.audio_url.trim())
                        && crate::http_engine::http_fetch_url_allowed(offer.audio_url.trim())))
        }
    }

    pub(crate) fn has_quick_handoff_duplicate_conflict(
        &self,
        offer: &crate::ResourceOffer,
        spec: &TaskSpec,
    ) -> bool {
        if spec.allow_duplicate {
            return false;
        }
        let without_password = |url: &str| {
            crate::duplicate::canonicalize_url(&hls_client::url_credentials::redact_ftp_passwords(
                url,
            ))
        };
        let want_url = without_password(&offer.url);
        let is_adaptive = matches!(
            spec.resource_kind,
            crate::ResourceKind::Hls | crate::ResourceKind::Dash | crate::ResourceKind::Live
        );
        let offer_variant = (
            offer.preferred_variant_id.trim(),
            offer.preferred_bandwidth,
            offer.preferred_height,
        );
        let offer_name_lower = crate::download_worker::provisional_task_name(spec)
            .trim()
            .to_lowercase();
        let offer_key = if offer.local_source_path.is_some() {
            String::new()
        } else if !offer.resource_key.trim().is_empty() {
            offer.resource_key.trim().to_string()
        } else {
            crate::http_engine::canonical_url_key(&offer.url)
        };
        let offer_page = crate::duplicate::canonicalize_url(&offer.source_page_url);
        let hls_remux_ts_to_mp4 = self
            .store
            .setting_bool("hls_remux_ts_to_mp4", true)
            .unwrap_or(true);
        let path_key = |path: &Path| path.to_string_lossy().replace('/', "\\").to_lowercase();
        let want_targets: Vec<String> = if spec.download_dir.trim().is_empty() {
            Vec::new()
        } else {
            let dir = Path::new(spec.download_dir.trim());
            crate::download_worker::TaskPaths::output_filename_candidates(spec, hls_remux_ts_to_mp4)
                .into_iter()
                .map(|name| path_key(&dir.join(name)))
                .collect()
        };

        for task in self.tasks() {
            if matches!(task.status.as_str(), "canceled" | "cancelled") {
                continue;
            }
            let stored_spec = self.task_spec(&task.task_id);
            let task_kind = stored_spec.map_or(task.resource_kind, |stored| stored.resource_kind);
            let same_kind = task_kind == spec.resource_kind;
            if same_kind && !want_url.is_empty() && without_password(&task.url) == want_url {
                if is_adaptive {
                    let same_variant = match stored_spec {
                        Some(stored) => {
                            (
                                stored.preferred_variant_id.trim(),
                                stored.preferred_bandwidth,
                                stored.preferred_height,
                            ) == offer_variant
                        }
                        None => offer_variant == ("", 0, 0),
                    };
                    if same_variant {
                        return true;
                    }
                } else {
                    return true;
                }
            }
            if (!same_kind || !is_adaptive) && !want_targets.is_empty() {
                let output = task.output_path.trim();
                let task_targets: Vec<String> = match stored_spec {
                    Some(stored)
                        if !matches!(task.status.as_str(), "completed" | "done")
                            && !stored.download_dir.trim().is_empty() =>
                    {
                        let dir = Path::new(stored.download_dir.trim());
                        // Active workers keep the remux option captured at startup.
                        let task_remux = hls_remux_ts_to_mp4
                            && !task.status_kind().is_some_and(|status| {
                                status.is_transferring() || status.is_processing()
                            });
                        crate::download_worker::TaskPaths::output_filename_candidates(
                            stored, task_remux,
                        )
                        .into_iter()
                        .map(|name| path_key(&dir.join(name)))
                        .collect()
                    }
                    _ => vec![path_key(Path::new(output))],
                };
                if task_targets
                    .iter()
                    .any(|target| want_targets.contains(target))
                {
                    return true;
                }
            }
            if !same_kind || is_adaptive {
                continue;
            }
            let task_name_lower = if !task.filename.trim().is_empty() {
                task.filename.trim().to_lowercase()
            } else if let Some(stored) = stored_spec {
                crate::download_worker::provisional_task_name(stored)
                    .trim()
                    .to_lowercase()
            } else {
                task.title.trim().to_lowercase()
            };
            let task_key = stored_spec
                .map(|stored| {
                    if stored.resource_key.trim().is_empty() {
                        crate::http_engine::canonical_url_key(&stored.url)
                    } else {
                        stored.resource_key.trim().to_string()
                    }
                })
                .unwrap_or_else(|| crate::http_engine::canonical_url_key(&task.url));
            if !offer_key.is_empty()
                && !offer_name_lower.is_empty()
                && task_key == offer_key
                && task_name_lower == offer_name_lower
            {
                return true;
            }
            if !offer_page.is_empty()
                && !offer_name_lower.is_empty()
                && crate::duplicate::canonicalize_url(&task.source_page_url) == offer_page
                && task_name_lower == offer_name_lower
            {
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn admit_handoff(&mut self, encoded: &str) -> Result<String, String> {
        self.admit_handoff_with_quick_spec(encoded, QuickHandoffPolicy::Disabled)
            .map(|(admitted, _)| admitted)
    }

    pub(crate) fn admit_handoff_with_quick_spec(
        &mut self,
        encoded: &str,
        quick_policy: QuickHandoffPolicy,
    ) -> Result<(String, Option<String>), String> {
        let original: crate::contract::BrowserHandoff = serde_json::from_str(encoded)
            .map_err(|error| format!("decode browser handoff: {error}"))?;
        let handoff = redact_urls(original.clone())?;
        if handoff.id.trim().is_empty()
            || handoff.offer.handoff_id != handoff.id
            || handoff.status != "pending"
            || handoff.presentation != "queued"
            || handoff.task_id.is_some()
        {
            return Err("浏览器交接初始状态无效".into());
        }
        // The coordinator holds the single Core lock across lookup, runtime
        // admission and commit. Retried Hosts cannot both admit the same offer.
        if !handoff.request_id.is_empty() {
            if let Some(existing) = self
                .store
                .query_handoffs(None, Some(&handoff.request_id), false)?
                .pop()
            {
                return Ok((existing, None));
            }
        }
        if !self
            .store
            .query_handoffs(Some(&handoff.id), None, false)?
            .is_empty()
        {
            return Err("交接编号已属于另一请求".into());
        }
        let resolved_quick_spec = match quick_policy {
            QuickHandoffPolicy::Prepared(spec, explicit_proxy) => Some((*spec, explicit_proxy)),
            QuickHandoffPolicy::Disabled => None,
        };
        if let Some((spec, explicit_proxy)) = resolved_quick_spec {
            if crate::download_worker::validate_filename(&spec.filename).is_ok()
                && !self.has_quick_handoff_duplicate_conflict(&original.offer, &spec)
            {
                let redacted_spec = redact_urls(spec.clone())?;
                let before = self.runtime.clone();
                let mut events = self.runtime.handle(CoreCommand::CreateTask {
                    spec: redacted_spec,
                });
                let created_task_id = events.iter().find_map(|envelope| match &envelope.event {
                    crate::CoreEvent::TaskCreated { snapshot } => Some(snapshot.task_id.clone()),
                    _ => None,
                });
                if let Some(task_id) = created_task_id {
                    let mut accepted_original = original;
                    accepted_original.status = "accepted".into();
                    accepted_original.presentation = "quick_accepted".into();
                    accepted_original.task_id = Some(task_id.clone());
                    let mut accepted_handoff = handoff;
                    accepted_handoff.status = "accepted".into();
                    accepted_handoff.presentation = "quick_accepted".into();
                    accepted_handoff.task_id = Some(task_id.clone());
                    events.extend(self.runtime.emit(crate::CoreEvent::HandoffResolved {
                        handoff_id: accepted_handoff.id.clone(),
                        task_id: Some(task_id.clone()),
                    }));
                    let encoded_accepted = serde_json::to_string(&accepted_handoff)
                        .map_err(|error| format!("encode browser handoff: {error}"))?;
                    if let Err(error) = self.store.apply_events_spec_and_handoff(
                        &events,
                        Some(&spec),
                        Some(&accepted_original),
                        Some(&explicit_proxy),
                    ) {
                        self.runtime = before;
                        return Err(error);
                    }
                    self.update_batch_disrupted_against(&before, &events);
                    self.committed(&events);
                    return Ok((encoded_accepted, Some(task_id)));
                }
                self.runtime = before;
            }
        }
        let encoded = serde_json::to_string(&handoff)
            .map_err(|error| format!("encode browser handoff: {error}"))?;
        let before = self.runtime.clone();
        let events = self.runtime.handle(CoreCommand::OfferResource {
            offer: handoff.offer.clone(),
        });
        if let Err(error) = self.store.apply_events_and_handoff(&events, &original) {
            self.runtime = before;
            return Err(error);
        }
        self.committed(&events);
        Ok((encoded, None))
    }

    pub fn handle(&mut self, command: CoreCommand) -> Result<Vec<EventEnvelope>, String> {
        self.handle_with_explicit_proxy(command, None)
    }

    /// Commit task creation and its explicit proxy together.
    pub(crate) fn create_task_with_explicit_proxy(
        &mut self,
        spec: TaskSpec,
        explicit_proxy: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        self.handle_with_explicit_proxy(CoreCommand::CreateTask { spec }, Some(explicit_proxy))
    }

    fn handle_with_explicit_proxy(
        &mut self,
        command: CoreCommand,
        explicit_proxy: Option<&str>,
    ) -> Result<Vec<EventEnvelope>, String> {
        match &command {
            CoreCommand::CreateTask { spec } => {
                crate::download_worker::validate_filename(&spec.filename)?;
            }
            CoreCommand::AcceptHandoff { filename, .. } => {
                crate::download_worker::validate_filename(filename)?;
            }
            _ => {}
        }
        // Runtime state, errors and idempotent replies only see redacted values.
        // The store takes the original accepted payload in the event transaction.
        let original = command;
        let mut command = redact_urls(original.clone())?;
        if let CoreCommand::OfferResource { offer } = &mut command {
            if offer.handoff_id.trim().is_empty() {
                offer.handoff_id = self.allocate_handoff_id()?;
            }
        }
        if let CoreCommand::GetTask { task_id } = &command {
            let event = if let Some(snapshot) = self.runtime.snapshot(task_id).cloned() {
                crate::CoreEvent::TaskUpdated { snapshot }
            } else {
                crate::CoreEvent::Error {
                    code: "task_not_found".into(),
                    message: format!("unknown task {task_id}"),
                }
            };
            return Ok(vec![EventEnvelope {
                sequence: self.runtime.latest_sequence(),
                event,
            }]);
        }
        if let CoreCommand::GetTaskLog { task_id } = &command {
            let mut lines = self.store.load_task_log(task_id, 500)?;
            if lines.is_empty() {
                lines = self
                    .runtime
                    .snapshot(task_id)
                    .map(|snapshot| snapshot.log_tail.clone())
                    .unwrap_or_default();
            }
            return self.emit(crate::CoreEvent::TaskLog {
                task_id: task_id.clone(),
                lines,
            });
        }
        if let CoreCommand::UpdateProgress {
            task_id,
            downloaded_bytes,
            total_bytes,
            speed_bytes_per_sec,
            stage,
            status,
        } = &command
        {
            let before_snapshot = self.runtime.snapshot(task_id).cloned();
            let state_changed = before_snapshot
                .as_ref()
                .is_some_and(|previous| previous.stage != *stage || previous.status != *status);
            let queue_was_idle = before_snapshot
                .as_ref()
                .is_some_and(|previous| !self.runtime.queue_has_live_work(&previous.queue_id));
            let event = self.runtime.progress_event(
                task_id,
                *downloaded_bytes,
                *total_bytes,
                *speed_bytes_per_sec,
                stage,
                status,
            );
            let events = vec![EventEnvelope {
                sequence: self.runtime.latest_sequence() + 1,
                event,
            }];
            let volatile = self.progress_is_volatile(&events[0].event);
            // 同一活动状态下到期的周期写库交给写线程（文件库）；状态/阶段变化仍在锁内同步提交。
            let deferred = !volatile
                && self.progress_writer.is_some()
                && self.progress_is_periodic(&events[0].event);
            if volatile || deferred {
                // 活动进度只进内存快照与事件环（同名事件、同一序号规则），SQLite 每任务
                // 至多每 5 s 写一次；序号由预留检查点覆盖，崩溃重启后不会重用。
                let sequence = events[0].sequence;
                if sequence > self.reserved_sequence {
                    let reserved = sequence.saturating_add(VOLATILE_SEQUENCE_RESERVE);
                    self.store.reserve_event_sequence(reserved)?;
                    self.reserved_sequence = reserved;
                }
                self.runtime.commit_progress(events[0].event.clone());
                self.update_batch_disrupted_for_events(
                    &events,
                    before_snapshot.as_ref(),
                    queue_was_idle,
                );
                self.volatile_tasks.insert(task_id.clone());
                if deferred {
                    if let (Some(writer), crate::CoreEvent::TaskProgress { snapshot }) =
                        (self.progress_writer.as_ref(), &events[0].event)
                    {
                        // 写线程只做带序号保护的 UPDATE：更新的同步写或删除总是优先。
                        writer.submit(crate::store::ProgressRow {
                            snapshot: snapshot.clone(),
                            sequence,
                        });
                        self.persisted_progress.insert(
                            snapshot.task_id.clone(),
                            PersistedProgress {
                                status: snapshot.status.clone(),
                                stage: snapshot.stage.clone(),
                                at: Instant::now(),
                            },
                        );
                    }
                }
                self.notify_committed(&events);
                return Ok(events);
            }
            // 失败时运行态和事件环尚未改变；成功后才发布同一序号并唤醒订阅者。
            self.store.apply_events(&events)?;
            self.runtime.commit_progress(events[0].event.clone());
            self.update_batch_disrupted_for_events(
                &events,
                before_snapshot.as_ref(),
                queue_was_idle,
            );
            self.committed(&events);
            if state_changed {
                crate::record_runtime_log(
                    "task_state_changed",
                    serde_json::json!({
                        "task_id": task_id, "stage": stage, "status": status,
                        "downloaded_bytes": downloaded_bytes, "total_bytes": total_bytes,
                    }),
                );
            }
            return Ok(events);
        }
        if let CoreCommand::RequestMediaPush { request } = &command {
            let active = self
                .store
                .query_handoffs(None, None, true)?
                .into_iter()
                .filter_map(|encoded| {
                    serde_json::from_str::<crate::MediaPushRequest>(&encoded).ok()
                })
                .find(|item| item.status == "pending");
            if let Some(active) = active {
                if active.id == request.id {
                    return Ok(Vec::new());
                }
                let mut rejected = request.clone();
                rejected.status = "failed".into();
                rejected.message = "已有投送请求正在等待设备选择".into();
                rejected.location.clear();
                return self.emit(crate::CoreEvent::MediaPushResolved { request: rejected });
            }
        }
        if let CoreCommand::ResolveMediaPush {
            request_id, status, ..
        } = &command
        {
            if matches!(status.as_str(), "done" | "failed" | "canceled") {
                let persisted = self
                    .store
                    .query_handoffs(Some(request_id), None, false)?
                    .into_iter()
                    .filter_map(|encoded| {
                        serde_json::from_str::<crate::MediaPushRequest>(&encoded).ok()
                    })
                    .find(|item| item.id == *request_id);
                match persisted {
                    Some(item) if item.status != "pending" => return Ok(Vec::new()),
                    Some(item) => self.runtime.restore_pending_media_push(item),
                    None => {}
                }
            }
        }
        let before = self.runtime.clone();
        let events = self.runtime.handle(command);
        let spec = events.iter().find_map(|envelope| match &envelope.event {
            crate::CoreEvent::TaskCreated { snapshot } => {
                self.runtime.task_spec(&snapshot.task_id).cloned()
            }
            _ => None,
        });
        if let Some(spec) = spec.as_ref() {
            if let Err(error) = crate::download_worker::validate_filename(&spec.filename) {
                self.runtime = before;
                return Err(error);
            }
        }
        let stored = match (original, events.as_slice()) {
            (
                CoreCommand::CreateTask { spec },
                [EventEnvelope {
                    event: crate::CoreEvent::TaskCreated { .. },
                    ..
                }],
            ) => {
                self.store
                    .apply_events_spec_and_handoff(&events, Some(&spec), None, explicit_proxy)
            }
            (
                CoreCommand::OfferResource { mut offer },
                [EventEnvelope {
                    sequence,
                    event: crate::CoreEvent::HandoffOffered { offer: admitted },
                }],
            ) => {
                offer.handoff_id.clone_from(&admitted.handoff_id);
                self.store.apply_events(&[EventEnvelope {
                    sequence: *sequence,
                    event: crate::CoreEvent::HandoffOffered { offer },
                }])
            }
            (
                CoreCommand::RequestMediaPush { request },
                [EventEnvelope {
                    sequence,
                    event: crate::CoreEvent::MediaPushRequested { .. },
                }],
            ) => self.store.apply_events(&[EventEnvelope {
                sequence: *sequence,
                event: crate::CoreEvent::MediaPushRequested { request },
            }]),
            (
                CoreCommand::AcceptHandoff {
                    spec_override: Some(override_spec),
                    ..
                },
                events_slice,
            ) if events_slice
                .iter()
                .any(|env| matches!(env.event, crate::CoreEvent::TaskCreated { .. })) =>
            {
                if let Err(error) = self.store.sanitize_urls(*override_spec) {
                    self.runtime = before;
                    return Err(error);
                }
                self.store.apply_events_and_spec(&events, spec.as_ref())
            }
            _ => self.store.apply_events_and_spec(&events, spec.as_ref()),
        };
        if let Err(error) = stored {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(events)
    }

    pub fn assign_queue_and_set_settings(
        &mut self,
        task_ids: Vec<String>,
        queue_id: String,
        values: &BTreeMap<String, serde_json::Value>,
    ) -> Result<Vec<EventEnvelope>, String> {
        if queue_id.trim().is_empty() {
            return Err("队列编号不能为空".into());
        }
        let changed = crate::CoreEvent::SettingsChanged {
            keys: values.keys().cloned().collect(),
        };
        if task_ids.is_empty() {
            let envelope = EventEnvelope {
                sequence: self.runtime.latest_sequence() + 1,
                event: changed,
            };
            self.store
                .apply_events_and_settings(std::slice::from_ref(&envelope), values)?;
            let events = self.runtime.emit(envelope.event);
            self.committed(&events);
            return Ok(events);
        }
        let before = self.runtime.clone();
        let mut events = self
            .runtime
            .handle(CoreCommand::AssignQueue { task_ids, queue_id });
        events.extend(self.runtime.emit(changed));
        if let Err(error) = self.store.apply_events_and_settings(&events, values) {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(events)
    }

    pub fn emit(&mut self, event: crate::CoreEvent) -> Result<Vec<EventEnvelope>, String> {
        let clean = redact_urls(event.clone())?;
        let envelope = EventEnvelope {
            sequence: self.runtime.latest_sequence() + 1,
            event: if matches!(event, crate::CoreEvent::Error { .. }) {
                clean.clone()
            } else {
                event
            },
        };
        // 单事件发布只改变事件环和序号；先提交数据库，无需复制整个运行态来回滚。
        self.store.apply_events(std::slice::from_ref(&envelope))?;
        let events = self.runtime.emit(clean);
        self.committed(&events);
        Ok(events)
    }

    pub fn tasks(&self) -> Vec<TaskSnapshot> {
        self.runtime.list_tasks()
    }

    pub(crate) fn scheduler_task_flags(&self) -> (bool, bool) {
        self.runtime.scheduler_task_flags()
    }

    pub(crate) fn transfer_summary(&self) -> (usize, u64) {
        self.runtime.transfer_summary()
    }

    pub(crate) fn batch_disrupted_for_queue(&self, queue_id: &str) -> Option<&BTreeSet<String>> {
        self.batch_disrupted.get(queue_id)
    }

    fn is_live_task_status(status: &str) -> bool {
        hls_protocol::status_is(status, hls_protocol::TaskStatus::is_live)
    }

    fn is_disrupted_task_status(status: &str) -> bool {
        matches!(status, "failed" | "canceled" | "cancelled")
    }

    fn clear_task_from_disrupted(&mut self, task_id: &str) {
        self.batch_disrupted.retain(|_, tasks| {
            tasks.remove(task_id);
            !tasks.is_empty()
        });
    }

    fn update_batch_disrupted_for_events(
        &mut self,
        events: &[EventEnvelope],
        before_snapshot: Option<&TaskSnapshot>,
        queue_was_idle: bool,
    ) {
        for envelope in events {
            match &envelope.event {
                crate::CoreEvent::TaskProgress { snapshot }
                | crate::CoreEvent::TaskUpdated { snapshot } => {
                    if Self::is_disrupted_task_status(&snapshot.status) {
                        let was_disrupted = before_snapshot
                            .is_some_and(|prev| Self::is_disrupted_task_status(&prev.status));
                        if !was_disrupted {
                            self.batch_disrupted
                                .entry(snapshot.queue_id.clone())
                                .or_default()
                                .insert(snapshot.task_id.clone());
                        }
                    } else if Self::is_live_task_status(&snapshot.status) {
                        let was_live = before_snapshot
                            .is_some_and(|prev| Self::is_live_task_status(&prev.status));
                        self.clear_task_from_disrupted(&snapshot.task_id);
                        if queue_was_idle && !was_live {
                            self.batch_disrupted.remove(&snapshot.queue_id);
                        }
                    }
                }
                crate::CoreEvent::TaskDeleted { task_id } => {
                    self.clear_task_from_disrupted(task_id);
                }
                _ => {}
            }
        }
    }

    fn update_batch_disrupted_against(&mut self, before: &CoreRuntime, events: &[EventEnvelope]) {
        for envelope in events {
            match &envelope.event {
                crate::CoreEvent::TaskCreated { snapshot } => {
                    if Self::is_live_task_status(&snapshot.status)
                        && !before.queue_has_live_work(&snapshot.queue_id)
                    {
                        self.batch_disrupted.remove(&snapshot.queue_id);
                    }
                }
                crate::CoreEvent::TaskUpdated { snapshot }
                | crate::CoreEvent::TaskProgress { snapshot } => {
                    let prev = before.snapshot(&snapshot.task_id);
                    let queue_changed = prev.is_some_and(|p| p.queue_id != snapshot.queue_id);
                    if queue_changed {
                        self.clear_task_from_disrupted(&snapshot.task_id);
                    }
                    if Self::is_disrupted_task_status(&snapshot.status) {
                        let was_disrupted =
                            prev.is_some_and(|p| Self::is_disrupted_task_status(&p.status));
                        if !was_disrupted {
                            self.batch_disrupted
                                .entry(snapshot.queue_id.clone())
                                .or_default()
                                .insert(snapshot.task_id.clone());
                        }
                    } else if Self::is_live_task_status(&snapshot.status) {
                        let was_live = prev.is_some_and(|p| Self::is_live_task_status(&p.status));
                        self.clear_task_from_disrupted(&snapshot.task_id);
                        if (!was_live || queue_changed)
                            && !before.queue_has_live_work(&snapshot.queue_id)
                        {
                            self.batch_disrupted.remove(&snapshot.queue_id);
                        }
                    }
                }
                crate::CoreEvent::TaskDeleted { task_id } => {
                    self.clear_task_from_disrupted(task_id);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn task_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<hls_protocol::TaskPage, String> {
        self.runtime.task_page(after, limit)
    }

    pub(crate) fn event_batch_after(
        &self,
        sequence: u64,
    ) -> Result<hls_protocol::EventBatch, String> {
        self.runtime.event_batch_after(sequence)
    }

    pub(crate) fn snapshot(&self, task_id: &str) -> Option<&TaskSnapshot> {
        self.runtime.snapshot(task_id)
    }

    pub fn mark_output_missing(
        &mut self,
        task_id: &str,
        missing: bool,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.mark_output_missing(task_id, missing);
        let events = self.runtime.events_after(sequence, 16);
        if events.is_empty() {
            return Ok(events);
        }
        if let Err(error) = self.store.apply_events_and_spec(&events, None) {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(events)
    }

    pub fn report_failure(
        &mut self,
        task_id: &str,
        failure: TaskFailure,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.report_failure(task_id, redact_urls(failure)?);
        let events = self.runtime.events_after(sequence, 16);
        if events.is_empty() {
            return Ok(events);
        }
        if let Err(error) = self.store.apply_events_and_spec(&events, None) {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(events)
    }

    /// A worker's terminal failure. When SQLite rejects the write the transition is still
    /// kept in the runtime and published (see `keep_unpersisted`), so the task never stays
    /// "running" without a worker. `Err` only reports that the state is not durable yet.
    pub(crate) fn settle_failure(
        &mut self,
        task_id: &str,
        failure: TaskFailure,
    ) -> Result<(), String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.report_failure(task_id, redact_urls(failure)?);
        let events = self.runtime.events_after(sequence, 16);
        if events.is_empty() {
            return Ok(());
        }
        match self.store.apply_events_and_spec(&events, None) {
            Ok(()) => {
                self.update_batch_disrupted_against(&before, &events);
                self.committed(&events);
                Ok(())
            }
            Err(error) => {
                self.keep_unpersisted(&before, &events);
                Err(error)
            }
        }
    }

    /// A worker's final status transition (paused/canceled/completed/re-queued), with the
    /// same guarantee as `settle_failure`: the runtime moves on even if SQLite fails.
    pub(crate) fn settle_progress(
        &mut self,
        task_id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        stage: &str,
        status: &str,
    ) -> Result<(), String> {
        let error = match self.handle(CoreCommand::UpdateProgress {
            task_id: task_id.into(),
            downloaded_bytes,
            total_bytes,
            speed_bytes_per_sec: 0,
            stage: stage.into(),
            status: status.into(),
        }) {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        let event =
            self.runtime
                .progress_event(task_id, downloaded_bytes, total_bytes, 0, stage, status);
        if !matches!(event, crate::CoreEvent::TaskProgress { .. }) {
            return Err(error);
        }
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.commit_progress(event);
        let events = self.runtime.events_after(sequence, 16);
        self.keep_unpersisted(&before, &events);
        Err(error)
    }

    /// Keeps runtime events whose SQLite write failed: the tasks become volatile so the
    /// next `flush_volatile_progress` (shutdown) retries the rows, the sequence is
    /// reserved when possible, and subscribers are woken. Startup recovery reconciles
    /// whatever never reached the store.
    fn keep_unpersisted(&mut self, before: &CoreRuntime, events: &[EventEnvelope]) {
        for envelope in events {
            if let crate::CoreEvent::TaskUpdated { snapshot }
            | crate::CoreEvent::TaskProgress { snapshot } = &envelope.event
            {
                self.volatile_tasks.insert(snapshot.task_id.clone());
            }
        }
        if let Some(last) = events.last() {
            if last.sequence > self.reserved_sequence {
                let reserved = last.sequence.saturating_add(VOLATILE_SEQUENCE_RESERVE);
                if self.store.reserve_event_sequence(reserved).is_ok() {
                    self.reserved_sequence = reserved;
                }
            }
        }
        self.update_batch_disrupted_against(before, events);
        self.notify_committed(events);
    }

    pub fn set_task_filename(
        &mut self,
        task_id: &str,
        filename: String,
    ) -> Result<Vec<EventEnvelope>, String> {
        crate::download_worker::validate_filename(&filename)?;
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.set_task_filename(task_id, filename);
        self.persist_runtime_events(before, sequence)
    }

    pub fn set_output_path(
        &mut self,
        task_id: &str,
        path: String,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.set_output_path(task_id, path);
        let events = self.runtime.events_after(sequence, 16);
        if events.is_empty() {
            return Ok(events);
        }
        if let Err(error) = self.store.apply_events_and_spec(&events, None) {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(events)
    }

    pub fn set_checksum_result(
        &mut self,
        task_id: &str,
        algorithm: String,
        actual: String,
        verified: bool,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime
            .set_checksum_result(task_id, algorithm, actual, verified);
        self.persist_runtime_events(before, sequence)
    }

    pub fn set_av_scan_result(
        &mut self,
        task_id: &str,
        result: AvScanStatus,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.set_av_scan_result(task_id, result);
        self.persist_runtime_events(before, sequence)
    }

    pub fn set_mirror_result(
        &mut self,
        task_id: &str,
        statuses: Vec<MirrorStatus>,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.set_mirror_result(task_id, statuses);
        self.persist_runtime_events(before, sequence)
    }

    pub(crate) fn pause_for_schedule(
        &mut self,
        task_id: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.pause_for_schedule(task_id);
        self.persist_runtime_events(before, sequence)
    }

    pub fn task_spec(&self, task_id: &str) -> Option<&TaskSpec> {
        self.runtime.task_spec(task_id)
    }

    pub(crate) fn task_explicit_proxy(&self, task_id: &str) -> Result<Option<String>, String> {
        self.store.task_explicit_proxy(task_id)
    }

    pub fn replace_spec(&mut self, task_id: &str, spec: TaskSpec) -> Result<(), String> {
        self.replace_spec_with_mode(task_id, spec, false)
    }

    pub fn replace_spec_clearing_error(
        &mut self,
        task_id: &str,
        spec: TaskSpec,
    ) -> Result<(), String> {
        self.replace_spec_with_mode(task_id, spec, true)
    }

    fn replace_spec_with_mode(
        &mut self,
        task_id: &str,
        spec: TaskSpec,
        clear_error: bool,
    ) -> Result<(), String> {
        crate::download_worker::validate_filename(&spec.filename)?;
        if self.runtime.snapshot(task_id).is_none() {
            return Err("任务不存在".into());
        }
        let clean = redact_urls(spec.clone())?;
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        if clear_error {
            self.runtime.replace_spec_clearing_error(task_id, clean);
        } else {
            self.runtime.replace_spec(task_id, clean);
        }
        let events = self.runtime.events_after(sequence, 16);
        if let Err(error) = self.store.apply_events_and_spec(&events, Some(&spec)) {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(())
    }

    pub(crate) fn defer_start_action(
        &mut self,
        task_id: &str,
        action: &str,
    ) -> Result<Vec<EventEnvelope>, String> {
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        self.runtime.defer_start_action(task_id, action);
        self.persist_runtime_events(before, sequence)
    }

    fn allocate_handoff_id(&mut self) -> Result<String, String> {
        // 已结束的接管不会恢复到内存，但重用编号会在处理新请求时改写旧记录。
        loop {
            let id = self.runtime.allocate_handoff_id();
            if self
                .store
                .query_handoffs(Some(&id), None, false)?
                .is_empty()
            {
                return Ok(id);
            }
        }
    }

    pub(crate) fn apply_armed_refresh(
        &mut self,
        task_id: &str,
        spec: TaskSpec,
        handoff_id: String,
        handoff: Option<crate::contract::BrowserHandoff>,
    ) -> Result<Vec<EventEnvelope>, String> {
        crate::download_worker::validate_filename(&spec.filename)?;
        if self.runtime.snapshot(task_id).is_none() {
            return Err(format!("unknown task {task_id}"));
        }
        let clean = redact_urls(spec.clone())?;
        let before = self.runtime.clone();
        let sequence = self.runtime.latest_sequence();
        let resolved_handoff_id = if handoff_id.trim().is_empty() {
            self.allocate_handoff_id()?
        } else {
            handoff_id
        };
        self.runtime.replace_spec_clearing_error(task_id, clean);
        let _ = self.runtime.emit(crate::CoreEvent::HandoffResolved {
            handoff_id: resolved_handoff_id,
            task_id: Some(task_id.to_string()),
        });
        let _ = self.runtime.emit(crate::CoreEvent::Toast {
            level: hls_protocol::ToastLevel::Info,
            message: "下载地址与凭据已刷新，正在断点续传".into(),
        });
        let events = self.runtime.events_after(sequence, 16);
        if let Err(error) =
            self.store
                .apply_events_spec_and_handoff(&events, Some(&spec), handoff.as_ref(), None)
        {
            self.runtime = before;
            return Err(error);
        }
        self.committed(&events);
        Ok(events)
    }

    pub fn pending_handoff(&self, handoff_id: &str) -> Option<crate::ResourceOffer> {
        self.runtime.pending_handoff(handoff_id).cloned()
    }

    pub fn take_pending_handoff(&mut self, handoff_id: &str) -> Option<crate::ResourceOffer> {
        self.runtime.take_pending_handoff(handoff_id)
    }

    pub fn latest_sequence(&self) -> u64 {
        self.runtime.latest_sequence()
    }

    pub fn browser_connected(&self) -> bool {
        self.runtime.browser_connected()
    }

    pub fn events_after(&self, sequence: u64, limit: usize) -> Vec<EventEnvelope> {
        self.runtime.events_after(sequence, limit)
    }

    pub fn store(&self) -> &CoreStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut CoreStore {
        &mut self.store
    }

    pub(crate) fn event_notify(&self) -> Arc<(Mutex<u64>, Condvar)> {
        Arc::clone(&self.event_notify)
    }

    /// Whether an UpdateProgress event may skip SQLite: the task is still in
    /// the same active status/stage that was last written, and that write is
    /// younger than [`PROGRESS_PERSIST_INTERVAL`].
    fn progress_is_volatile(&self, event: &crate::CoreEvent) -> bool {
        let crate::CoreEvent::TaskProgress { snapshot } = event else {
            return false;
        };
        if !progress_status_is_active(&snapshot.status) {
            return false;
        }
        self.persisted_progress
            .get(&snapshot.task_id)
            .is_some_and(|persisted| {
                persisted.status == snapshot.status
                    && persisted.stage == snapshot.stage
                    && persisted.at.elapsed() < PROGRESS_PERSIST_INTERVAL
            })
    }

    /// Whether a non-volatile UpdateProgress is only the periodic refresh of
    /// an unchanged active state (status and stage equal to the last write,
    /// interval elapsed) rather than a state change.
    fn progress_is_periodic(&self, event: &crate::CoreEvent) -> bool {
        let crate::CoreEvent::TaskProgress { snapshot } = event else {
            return false;
        };
        progress_status_is_active(&snapshot.status)
            && self
                .persisted_progress
                .get(&snapshot.task_id)
                .is_some_and(|persisted| {
                    persisted.status == snapshot.status && persisted.stage == snapshot.stage
                })
    }

    /// Waits until the progress writer committed every queued row. Used by an
    /// orderly shutdown and by tests; the hot path never waits.
    pub fn wait_progress_writer_idle(&self) {
        if let Some(writer) = self.progress_writer.as_ref() {
            writer.wait_idle();
        }
    }

    /// Bookkeeping after events reached SQLite, then subscriber notification.
    fn committed(&mut self, events: &[EventEnvelope]) {
        let now = Instant::now();
        for envelope in events {
            match &envelope.event {
                crate::CoreEvent::TaskCreated { snapshot }
                | crate::CoreEvent::TaskUpdated { snapshot }
                | crate::CoreEvent::TaskProgress { snapshot } => {
                    self.persisted_progress.insert(
                        snapshot.task_id.clone(),
                        PersistedProgress {
                            status: snapshot.status.clone(),
                            stage: snapshot.stage.clone(),
                            at: now,
                        },
                    );
                    self.volatile_tasks.remove(&snapshot.task_id);
                    // 同步写入的状态更新；写线程中排队的旧行已无意义。
                    if let Some(writer) = self.progress_writer.as_ref() {
                        writer.discard(&snapshot.task_id);
                    }
                }
                crate::CoreEvent::TaskDeleted { task_id } => {
                    self.persisted_progress.remove(task_id);
                    self.volatile_tasks.remove(task_id);
                    if let Some(writer) = self.progress_writer.as_ref() {
                        writer.discard(task_id);
                    }
                }
                _ => {}
            }
        }
        if events
            .iter()
            .any(|envelope| crate::store::event_requires_store_write(&envelope.event))
        {
            if let Some(last) = events.last() {
                // The store checkpoint is strictly monotonic; never regress reserved_sequence.
                self.reserved_sequence = self.reserved_sequence.max(last.sequence);
            }
        }
        self.notify_committed(events);
    }

    /// Writes every in-memory progress snapshot that is newer than its SQLite
    /// row. Called on drop and available for an orderly shutdown.
    pub fn flush_volatile_progress(&mut self) -> Result<(), String> {
        if self.volatile_tasks.is_empty() {
            return Ok(());
        }
        let snapshots: Vec<TaskSnapshot> = self
            .volatile_tasks
            .iter()
            .filter_map(|task_id| self.runtime.snapshot(task_id).cloned())
            .collect();
        // Reserved sequences protect restart, but are not revisions of task rows.
        // A future row revision would reject subsequent periodic writer updates.
        let sequence = self.runtime.latest_sequence();
        self.store.persist_task_snapshots(&snapshots, sequence)?;
        let now = Instant::now();
        for snapshot in &snapshots {
            self.persisted_progress.insert(
                snapshot.task_id.clone(),
                PersistedProgress {
                    status: snapshot.status.clone(),
                    stage: snapshot.stage.clone(),
                    at: now,
                },
            );
        }
        self.volatile_tasks.clear();
        self.reserved_sequence = self.reserved_sequence.max(sequence);
        Ok(())
    }

    fn notify_committed(&self, events: &[EventEnvelope]) {
        let Some(last) = events.last() else {
            return;
        };
        if let Ok(mut sequence) = self.event_notify.0.lock() {
            *sequence = last.sequence;
            self.event_notify.1.notify_all();
        }
    }

    fn persist_runtime_events(
        &mut self,
        before: CoreRuntime,
        sequence: u64,
    ) -> Result<Vec<EventEnvelope>, String> {
        let events = self.runtime.events_after(sequence, 16);
        if events.is_empty() {
            return Ok(events);
        }
        if let Err(error) = self.store.apply_events_and_spec(&events, None) {
            self.runtime = before;
            return Err(error);
        }
        self.update_batch_disrupted_against(&before, &events);
        self.committed(&events);
        Ok(events)
    }

    pub(crate) fn from_store(store: CoreStore) -> Result<Self, String> {
        let runtime = Self::load_runtime(&store)?;
        let progress_writer = store
            .open_progress_writer_connection()
            .and_then(crate::progress_writer::ProgressWriter::start);
        Ok(Self {
            event_notify: Arc::new((Mutex::new(runtime.latest_sequence()), Condvar::new())),
            reserved_sequence: runtime.latest_sequence(),
            progress_writer,
            runtime,
            store,
            persisted_progress: HashMap::new(),
            volatile_tasks: BTreeSet::new(),
            batch_disrupted: BTreeMap::new(),
            presenter_bridge: PresenterBridge::new(),
        })
    }
    pub fn flush_for_shutdown(&mut self) -> Result<(), String> {
        if let Some(mut writer) = self.progress_writer.take() {
            writer.shutdown();
        }
        self.flush_volatile_progress()?;
        let latest = self.runtime.latest_sequence();
        if latest > self.reserved_sequence {
            self.store.reserve_event_sequence(latest)?;
            self.reserved_sequence = latest;
        }
        Ok(())
    }
}

impl Drop for PersistentCore {
    fn drop(&mut self) {
        if let Err(error) = self.flush_for_shutdown() {
            crate::record_runtime_log("progress_flush_failed", serde_json::json!({"error": error}));
        }
    }
}

mod recovery;

fn progress_status_is_active(status: &str) -> bool {
    hls_protocol::status_is(status, |status| {
        status.is_transferring() || status.is_processing()
    })
}

#[cfg(test)]
mod tests;
