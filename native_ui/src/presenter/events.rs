//! Events.

use crate::*;

pub(crate) struct ClipboardOfferFilter {
    pub(crate) recent: VecDeque<(Vec<String>, std::time::Instant)>,
    pub(crate) cooldown: Duration,
    pub(crate) max_entries: usize,
}

impl Default for ClipboardOfferFilter {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            cooldown: Duration::from_secs(30),
            max_entries: 16,
        }
    }
}

impl ClipboardOfferFilter {
    pub(crate) fn accept(
        &mut self,
        urls: &[String],
        now: std::time::Instant,
    ) -> Option<Vec<String>> {
        let mut normalized = Vec::new();
        for raw in urls {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !normalized.iter().any(|existing| existing == trimmed) {
                normalized.push(trimmed.to_owned());
            }
        }
        if normalized.is_empty() {
            return None;
        }
        while let Some((_, at)) = self.recent.front() {
            if now.saturating_duration_since(*at) >= self.cooldown {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if self.recent.iter().any(|(batch, _)| batch == &normalized) {
            return None;
        }
        self.recent.push_back((normalized.clone(), now));
        while self.recent.len() > self.max_entries {
            self.recent.pop_front();
        }
        Some(normalized)
    }
}

#[derive(Clone)]
pub(crate) struct EventLoopState {
    pub(crate) pending: Arc<Mutex<VecDeque<ResourceOffer>>>,
    pub(crate) active_handoff: Arc<Mutex<Option<String>>>,
    pub(crate) claiming_handoff: Arc<Mutex<Option<String>>>,
    pub(crate) offer_worker: mpsc::Sender<OfferPresentJob>,
    pub(crate) presenter_settings: Arc<Mutex<PresenterSettings>>,
    pub(crate) known_tasks: SharedKnownTasks,
    pub(crate) known_task_variants: Arc<Mutex<HashMap<String, VariantSelection>>>,
    pub(crate) quick_failed: Arc<Mutex<HashSet<String>>>,
    pub(crate) confirm_dir_overridden: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) core_online: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) core_revive_in_flight: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) disk_space_probe: ConfirmDiskSpaceProbe,
    pub(crate) browser_connected: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) allow_cold_quick_hud: bool,
}

pub(crate) fn event_loop(
    tx: mpsc::SyncSender<Vec<EventEnvelope>>,
    mut after: u64,
    confirm: slint::Weak<ConfirmWindow>,
    state: EventLoopState,
) {
    let shutdown_quit_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let presenter_quitting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    loop {
        if presenter_quitting.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let Ok(mut client) = CoreIpcClient::connect() else {
            if state
                .core_online
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                let _ = confirm
                    .upgrade_in_event_loop(|item| item.invoke_core_connection_changed(false));
            }
            if should_quit_for_user_shutdown(
                hls_client::is_user_shutdown_active(),
                state
                    .core_revive_in_flight
                    .load(std::sync::atomic::Ordering::Acquire),
            ) {
                if shutdown_quit_pending
                    .compare_exchange(
                        false,
                        true,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    )
                    .is_ok()
                {
                    let revive_in_flight = Arc::clone(&state.core_revive_in_flight);
                    let pending_flag = Arc::clone(&shutdown_quit_pending);
                    let quitting_flag = Arc::clone(&presenter_quitting);
                    if confirm
                        .upgrade_in_event_loop(move |_item| {
                            if should_quit_for_user_shutdown(
                                hls_client::is_user_shutdown_active(),
                                revive_in_flight.load(std::sync::atomic::Ordering::Acquire),
                            ) {
                                quitting_flag.store(true, std::sync::atomic::Ordering::Release);
                                trace(
                                    "core offline with user-shutdown marker active; exiting presenter event loop",
                                );
                                let _ = slint::quit_event_loop();
                            } else {
                                pending_flag.store(false, std::sync::atomic::Ordering::Release);
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            thread::sleep(Duration::from_millis(200));
            continue;
        };
        shutdown_quit_pending.store(false, std::sync::atomic::Ordering::Release);
        let Ok((tasks, latest_sequence)) = client.snapshot_state() else {
            if state
                .core_online
                .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                let _ = confirm
                    .upgrade_in_event_loop(|item| item.invoke_core_connection_changed(false));
            }
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        state
            .core_online
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Ok(page) = client.task_page(None, 1) {
            state
                .browser_connected
                .store(page.browser_connected, std::sync::atomic::Ordering::Relaxed);
        }
        if let Ok(mut known_tasks) = state.known_tasks.lock() {
            known_tasks.reset(tasks.clone(), latest_sequence);
        }
        if confirm
            .upgrade_in_event_loop(move |item| {
                item.invoke_core_connection_changed(true);
                item.invoke_core_resynced(latest_sequence.to_string().into());
            })
            .is_err()
        {
            return;
        }
        let (restored, restored_variants, recent_quick_ids) =
            load_handoff_state_with_recent_quick(&mut client, current_unix_ms());
        // 重连后用快照恢复正在传输的任务，以及在冷启动/重连快照窗口内刚完成的静默快速下载任务。
        let replay = snapshot_replay_envelopes(
            tasks,
            latest_sequence,
            &recent_quick_ids,
            state.allow_cold_quick_hud,
        );
        if !replay.is_empty()
            && (tx.send(replay).is_err()
                || confirm
                    .upgrade_in_event_loop(|item| item.invoke_core_events_ready())
                    .is_err())
        {
            return;
        }
        let resync_state = state.clone();
        if confirm
            .upgrade_in_event_loop(move |item| {
                if let Ok(mut failed) = resync_state.quick_failed.lock() {
                    let active_ids: HashSet<&str> =
                        restored.iter().map(|o| o.handoff_id.as_str()).collect();
                    failed.retain(|id| active_ids.contains(id.as_str()));
                }
                if let Ok(mut items) = resync_state.pending.lock() {
                    *items = restored;
                }
                if let Ok(mut variants) = resync_state.known_task_variants.lock() {
                    *variants = restored_variants;
                }
                show_next_offer(&item.as_weak(), &resync_state);
            })
            .is_err()
        {
            return;
        }
        if latest_sequence != after {
            trace(&format!(
                "snapshot advanced event cursor from {after} to {latest_sequence}"
            ));
        }
        // The snapshot replaces the preceding history, including a covered ring
        // or a restarted Core. Reusing the stale cursor would resync forever.
        after = latest_sequence;
        trace(&format!("event client connected after={after}"));
        let mut last_lease_renewal = std::time::Instant::now();
        while let Ok(events) = client.wait_events(after, 5_000) {
            if let Some(last) = events.last() {
                after = last.sequence;
            }
            if !events.is_empty() {
                trace(&format!("received {} events through {after}", events.len()));
            }
            let mut batched = Vec::new();
            let mut shutting_down = false;
            for envelope in events {
                if !route_event_loop_envelope(
                    envelope,
                    &state,
                    &mut batched,
                    &mut shutting_down,
                    |action| confirm.upgrade_in_event_loop(action).is_ok(),
                ) {
                    return;
                }
            }
            if !batched.is_empty() {
                if tx.send(batched).is_err() {
                    return;
                }
                if confirm
                    .upgrade_in_event_loop(|item| item.invoke_core_events_ready())
                    .is_err()
                {
                    return;
                }
            }
            if shutting_down {
                trace("event loop stopping cleanly after CoreEvent::Shutdown");
                return;
            }
            if last_lease_renewal.elapsed() >= Duration::from_secs(5) {
                let active = state
                    .active_handoff
                    .lock()
                    .ok()
                    .and_then(|value| value.clone());
                if let Some(handoff_id) = active {
                    if client
                        .command(CoreCommand::PresentHandoff {
                            handoff_id: handoff_id.clone(),
                            ok: true,
                            presenter_id: presenter_id().into(),
                        })
                        .is_err()
                    {
                        // 续期返回时，界面可能已切换到下一条，不能误关新窗口。
                        let active = Arc::clone(&state.active_handoff);
                        let _ = confirm.upgrade_in_event_loop(move |item| {
                            if let Ok(mut value) = active.lock() {
                                if value.as_deref() != Some(handoff_id.as_str()) {
                                    return;
                                }
                                *value = None;
                            }
                            let _ = item.hide();
                        });
                        break;
                    }
                } else if state
                    .pending
                    .lock()
                    .map(|items| !items.is_empty())
                    .unwrap_or(false)
                {
                    let offer_state = state.clone();
                    let _ = confirm.upgrade_in_event_loop(move |item| {
                        show_next_offer(&item.as_weak(), &offer_state);
                    });
                }
                last_lease_renewal = std::time::Instant::now();
            }
        }
        if state
            .core_online
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            let _ =
                confirm.upgrade_in_event_loop(|item| item.invoke_core_connection_changed(false));
        }
    }
}

pub(crate) fn resolve_handoff_in_state(
    state: &EventLoopState,
    handoff_id: &str,
    task_id: Option<&str>,
) {
    if let Ok(mut failed) = state.quick_failed.lock() {
        failed.remove(handoff_id);
    }
    let resolved_variant = state.pending.lock().ok().and_then(|mut items| {
        let variant = items
            .iter()
            .find(|entry| entry.handoff_id == handoff_id)
            .map(VariantSelection::from_offer);
        items.retain(|entry| entry.handoff_id != handoff_id);
        variant
    });
    if let (Some(task_id), Some(variant)) = (task_id, resolved_variant) {
        if let Ok(mut variants) = state.known_task_variants.lock() {
            variants.insert(task_id.to_owned(), variant);
        }
    }
}

pub(crate) fn route_event_loop_envelope(
    envelope: EventEnvelope,
    state: &EventLoopState,
    batched: &mut Vec<EventEnvelope>,
    shutting_down: &mut bool,
    mut run_on_ui: impl FnMut(Box<dyn FnOnce(ConfirmWindow) + Send>) -> bool,
) -> bool {
    match envelope.event {
        CoreEvent::HandoffOffered { offer } => {
            let offer_state = state.clone();
            run_on_ui(Box::new(move |item| {
                if let Ok(mut items) = offer_state.pending.lock() {
                    if !items
                        .iter()
                        .any(|entry| entry.handoff_id == offer.handoff_id)
                    {
                        items.push_back(offer);
                    }
                }
                show_next_offer(&item.as_weak(), &offer_state);
            }))
        }
        CoreEvent::HandoffResolved {
            ref handoff_id,
            ref task_id,
        } => {
            let resolved_handoff_id = handoff_id.clone();
            let resolved_task_id = task_id.clone();
            let offer_state = state.clone();
            if !run_on_ui(Box::new(move |item| {
                resolve_handoff_in_state(
                    &offer_state,
                    &resolved_handoff_id,
                    resolved_task_id.as_deref(),
                );
                show_next_offer(&item.as_weak(), &offer_state);
            })) {
                return false;
            }
            batched.push(envelope);
            true
        }
        event => {
            if matches!(event, CoreEvent::Shutdown) {
                *shutting_down = true;
            }
            if let CoreEvent::BrowserStatus { connected, .. } = &event {
                state
                    .browser_connected
                    .store(*connected, std::sync::atomic::Ordering::Relaxed);
            }
            if let CoreEvent::TaskDeleted { ref task_id } = event {
                if let Ok(mut variants) = state.known_task_variants.lock() {
                    variants.remove(task_id);
                }
            }
            update_known_tasks(&state.known_tasks, envelope.sequence, &event);
            batched.push(EventEnvelope {
                sequence: envelope.sequence,
                event,
            });
            true
        }
    }
}

pub(crate) const COLD_QUICK_COMPLETE_WINDOW_MS: u64 = 10_000;

pub(crate) fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub(crate) fn load_handoff_state_with_recent_quick(
    client: &mut CoreIpcClient,
    now_ms: u64,
) -> (
    VecDeque<ResourceOffer>,
    HashMap<String, VariantSelection>,
    HashSet<String>,
) {
    match client.query_handoffs(None, None, false) {
        Ok(encoded) => decode_handoff_state_at(encoded, now_ms),
        Err(error) => {
            trace(&format!("恢复浏览器接管请求失败: {error}"));
            (VecDeque::new(), HashMap::new(), HashSet::new())
        }
    }
}

pub(crate) fn decode_handoff_state(
    encoded: Vec<String>,
) -> (VecDeque<ResourceOffer>, HashMap<String, VariantSelection>) {
    let (pending, variants, _) = decode_handoff_state_at(encoded, 0);
    (pending, variants)
}

pub(crate) fn decode_handoff_state_at(
    encoded: Vec<String>,
    now_ms: u64,
) -> (
    VecDeque<ResourceOffer>,
    HashMap<String, VariantSelection>,
    HashSet<String>,
) {
    let mut pending = VecDeque::new();
    let mut pending_ids = HashSet::new();
    let mut variants = HashMap::new();
    let mut recent_quick_tasks = HashSet::new();
    for encoded in encoded {
        let handoff = match serde_json::from_str::<PersistedHandoff>(&encoded) {
            Ok(handoff) => handoff,
            Err(error) => {
                trace(&format!("忽略损坏的持久化接管请求: {error}"));
                continue;
            }
        };
        if let Some(task_id) = handoff.task_id.filter(|id| !id.is_empty()) {
            if handoff.presentation == "quick_accepted"
                && now_ms > 0
                && handoff.created_at_ms > 0
                && now_ms.saturating_sub(handoff.created_at_ms) <= COLD_QUICK_COMPLETE_WINDOW_MS
            {
                recent_quick_tasks.insert(task_id.clone());
            }
            variants.insert(task_id, VariantSelection::from_offer(&handoff.offer));
        }
        if handoff.status == "pending"
            && !matches!(handoff.presentation.as_str(), "fallback" | "workbench")
            && pending_ids.insert(handoff.offer.handoff_id.clone())
        {
            pending.push_back(handoff.offer);
        }
    }
    (pending, variants, recent_quick_tasks)
}

/// Tasks that finished before this presenter started must not raise the completion
/// toast again when a later update (queue move, rename, reorder) touches them; only the
/// recent quick tasks keep their cold-start toast.
pub(crate) fn already_completed_task_ids(
    tasks: &[TaskSnapshot],
    recent_quick_task_ids: &HashSet<String>,
) -> HashSet<String> {
    tasks
        .iter()
        .filter(|task| {
            crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed)
                && !recent_quick_task_ids.contains(&task.task_id)
        })
        .map(|task| task.task_id.clone())
        .collect()
}

pub(crate) fn recent_quick_completed_tasks_for_cold_hud(
    tasks: &[TaskSnapshot],
    recent_quick_task_ids: &HashSet<String>,
) -> Vec<TaskSnapshot> {
    if recent_quick_task_ids.is_empty() {
        return Vec::new();
    }
    tasks
        .iter()
        .filter(|task| {
            recent_quick_task_ids.contains(&task.task_id)
                && crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed)
        })
        .cloned()
        .collect()
}

pub(crate) fn snapshot_replay_envelopes(
    tasks: Vec<TaskSnapshot>,
    latest_sequence: u64,
    recent_quick_task_ids: &HashSet<String>,
    allow_cold_quick_hud: bool,
) -> Vec<EventEnvelope> {
    tasks
        .into_iter()
        .filter(|task| {
            task_is_active(&task.status)
                || (allow_cold_quick_hud
                    && recent_quick_task_ids.contains(&task.task_id)
                    && crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed))
        })
        .map(|snapshot| EventEnvelope {
            sequence: latest_sequence,
            event: CoreEvent::TaskUpdated { snapshot },
        })
        .collect()
}

// 输入为 rcWork 的物理尺寸；紧凑窗口不能超出可用工作区。

/// Presenter-side task cache. Every write carries the Core event sequence so a command
/// response that arrives late on another thread (e.g. `TaskCreated` from AcceptHandoff)
/// can never overwrite a newer state the event stream already delivered.
#[derive(Debug, Default)]
pub(crate) struct KnownTasks {
    tasks: Vec<TaskSnapshot>,
    versions: HashMap<String, u64>,
    snapshot_sequence: u64,
}

pub(crate) type SharedKnownTasks = Arc<Mutex<KnownTasks>>;

impl KnownTasks {
    pub(crate) fn from_snapshot(tasks: Vec<TaskSnapshot>, sequence: u64) -> Self {
        Self {
            tasks,
            versions: HashMap::new(),
            snapshot_sequence: sequence,
        }
    }

    /// Replace the cache with a fresh Core snapshot. Versions newer than the snapshot
    /// survive, so a delete or update applied after the snapshot was taken is not undone.
    pub(crate) fn reset(&mut self, tasks: Vec<TaskSnapshot>, sequence: u64) {
        self.versions.retain(|_, version| *version > sequence);
        let versions = &self.versions;
        let mut newer: HashMap<String, TaskSnapshot> = std::mem::take(&mut self.tasks)
            .into_iter()
            .filter(|task| versions.contains_key(&task.task_id))
            .map(|task| (task.task_id.clone(), task))
            .collect();
        let mut merged: Vec<TaskSnapshot> = tasks
            .into_iter()
            .filter_map(|task| {
                if versions.contains_key(&task.task_id) {
                    newer.remove(&task.task_id)
                } else {
                    Some(task)
                }
            })
            .collect();
        merged.extend(newer.into_values());
        self.tasks = merged;
        self.snapshot_sequence = self.snapshot_sequence.max(sequence);
    }

    /// Apply one event. Returns false when the event is older than what the cache holds.
    pub(crate) fn apply(&mut self, sequence: u64, event: &CoreEvent) -> bool {
        let (id, snapshot) = match event {
            CoreEvent::TaskCreated { snapshot }
            | CoreEvent::TaskUpdated { snapshot }
            | CoreEvent::TaskProgress { snapshot } => (&snapshot.task_id, Some(snapshot)),
            CoreEvent::TaskDeleted { task_id } => (task_id, None),
            _ => return false,
        };
        if sequence <= self.snapshot_sequence
            || self
                .versions
                .get(id)
                .is_some_and(|version| *version >= sequence)
        {
            return false;
        }
        self.versions.insert(id.clone(), sequence);
        match snapshot {
            Some(snapshot) => {
                if let Some(index) = self.tasks.iter().position(|item| &item.task_id == id) {
                    self.tasks[index] = snapshot.clone();
                } else {
                    self.tasks.push(snapshot.clone());
                }
            }
            None => self.tasks.retain(|item| &item.task_id != id),
        }
        true
    }

    pub(crate) fn tasks(&self) -> &[TaskSnapshot] {
        &self.tasks
    }
}

pub(crate) fn update_known_tasks(tasks: &SharedKnownTasks, sequence: u64, event: &CoreEvent) {
    if let Ok(mut tasks) = tasks.lock() {
        tasks.apply(sequence, event);
    }
}

pub(crate) fn should_auto_open_workbench(
    native_workbench: bool,
    workbench_missing: bool,
    event: &CoreEvent,
) -> bool {
    native_workbench
        && workbench_missing
        && (matches!(
            event,
            CoreEvent::UiShow { surface } if surface == "main" || surface == "new_download"
        ) || matches!(
            event,
            CoreEvent::DuplicateOffered { .. } | CoreEvent::UpdateInstallResult { .. }
        ))
}
