//! Small, deterministic state machine shared by v7 Core clients.
//!
//! Persistence and transfer workers attach to this state machine; clients
//! exchange the shared contract instead of owning separate task state.

use crate::connection_parts::{paint_from_ranges, summarize};
use crate::contract::{
    AvScanStatus, CoreCommand, CoreEvent, EventEnvelope, MediaPushRequest, MirrorStatus,
    ResourceKind, ResourceOffer, TaskFailure, TaskSnapshot, TaskSpec,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

#[derive(Debug, Default, Clone)]
pub struct CoreRuntime {
    // 持久化失败需要完整回滚；检查点共享未修改负载，避免每次进度更新复制历史事件。
    tasks: BTreeMap<String, Arc<TaskSnapshot>>,
    specs: BTreeMap<String, Arc<TaskSpec>>,
    pending_handoffs: BTreeMap<String, ResourceOffer>,
    media_push_requests: BTreeMap<String, MediaPushRequest>,
    events: VecDeque<Arc<EventEnvelope>>,
    command_events: Option<Vec<EventEnvelope>>,
    next_task: u64,
    next_handoff: u64,
    sequence: u64,
    last_browser_hello: Option<std::time::Instant>,
}

impl CoreRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_state(
        snapshots: impl IntoIterator<Item = TaskSnapshot>,
        specs: impl IntoIterator<Item = (String, TaskSpec)>,
        sequence: u64,
    ) -> Self {
        let mut runtime = Self::new();
        runtime.sequence = sequence;
        runtime.next_handoff = sequence;
        for mut snapshot in snapshots {
            if let Some(number) = snapshot
                .task_id
                .strip_prefix("task-")
                .and_then(|value| value.parse::<u64>().ok())
            {
                runtime.next_task = runtime.next_task.max(number);
            }
            if snapshot.mirror_status.is_empty() {
                snapshot.mirror_status = snapshot
                    .mirrors
                    .iter()
                    .map(|url| MirrorStatus {
                        url: url.clone(),
                        state: "pending".into(),
                        ..MirrorStatus::default()
                    })
                    .collect();
            }
            snapshot.available_actions = legal_actions(&snapshot);
            clear_inactive_telemetry(&mut snapshot);
            runtime
                .tasks
                .insert(snapshot.task_id.clone(), Arc::new(snapshot));
        }
        for (task_id, mut spec) in specs {
            if let Some(snapshot) = runtime.tasks.get_mut(&task_id).map(Arc::make_mut) {
                spec.queue_id = snapshot.queue_id.clone();
                snapshot.speed_limit_kib = spec.speed_limit_kib;
                snapshot.max_workers = spec.concurrency;
                if snapshot.source_page_url.is_empty() && !spec.source_page_url.is_empty() {
                    snapshot.source_page_url = spec.source_page_url.clone();
                }
            }
            runtime.specs.insert(task_id, Arc::new(spec));
        }
        runtime
    }

    pub fn handle(&mut self, command: CoreCommand) -> Vec<EventEnvelope> {
        self.command_events = Some(Vec::new());
        match command {
            CoreCommand::Ping => {
                self.publish(CoreEvent::Ready {
                    protocol: crate::V7_PROTOCOL_NAME.into(),
                    version: crate::V7_PROTOCOL_VERSION,
                });
            }
            CoreCommand::CreateTask { spec } => {
                let snapshot = self.create_task(spec);
                self.publish(CoreEvent::TaskCreated { snapshot });
            }
            CoreCommand::TaskAction { task_id, action } => self.action(&task_id, &action),
            CoreCommand::UpdateProgress {
                task_id,
                downloaded_bytes,
                total_bytes,
                speed_bytes_per_sec,
                stage,
                status,
            } => {
                let event = self.progress_event(
                    &task_id,
                    downloaded_bytes,
                    total_bytes,
                    speed_bytes_per_sec,
                    &stage,
                    &status,
                );
                self.commit_progress(event);
            }
            CoreCommand::OfferResource { mut offer } => {
                if offer.handoff_id.trim().is_empty() {
                    offer.handoff_id = self.allocate_handoff_id();
                }
                self.pending_handoffs
                    .insert(offer.handoff_id.clone(), offer.clone());
                self.publish(CoreEvent::HandoffOffered { offer });
            }
            CoreCommand::AcceptHandoff {
                handoff_id,
                filename,
                download_dir,
                start_paused,
                queue_id,
                spec_override,
                ..
            } => self.accept_handoff(
                &handoff_id,
                &filename,
                &download_dir,
                start_paused,
                &queue_id,
                spec_override.map(|boxed| *boxed),
            ),
            CoreCommand::RejectHandoff {
                handoff_id,
                suppress_site_kind: _,
            } => self.reject_handoff(&handoff_id),
            CoreCommand::RequestMediaPush { request } => {
                self.media_push_requests
                    .insert(request.id.clone(), request.clone());
                self.publish(CoreEvent::MediaPushRequested { request });
            }
            CoreCommand::ResolveMediaPush {
                request_id,
                status,
                message,
                location,
            } => {
                if !matches!(status.as_str(), "done" | "failed" | "canceled") {
                    self.publish(CoreEvent::Error {
                        code: "media_push_status_invalid".into(),
                        message: format!("媒体推送终态无效: {status}"),
                    });
                } else if let Some(mut request) = self.media_push_requests.remove(&request_id) {
                    request.status = status;
                    request.message = message;
                    request.location = location;
                    self.publish(CoreEvent::MediaPushResolved { request });
                } else {
                    self.publish(CoreEvent::Error {
                        code: "media_push_not_found".into(),
                        message: "媒体推送请求不存在、已结束或已过期".into(),
                    });
                }
            }
            CoreCommand::OpenMain { .. } => {
                self.publish(CoreEvent::UiShow {
                    surface: "main".into(),
                });
            }
            CoreCommand::HideMain => {
                self.publish(CoreEvent::UiShow {
                    surface: "hide".into(),
                });
            }
            CoreCommand::UiReady { launch_id, surface } => {
                self.publish(CoreEvent::UiReady { launch_id, surface });
            }
            CoreCommand::Shutdown => {}
            CoreCommand::ReorderQueue { task_id, delta } => self.reorder(&task_id, delta),
            CoreCommand::PlaceQueue { task_id, before_id } => self.place(&task_id, &before_id),
            CoreCommand::AssignQueue { task_ids, queue_id } => {
                self.assign_queue(&task_ids, &queue_id)
            }
            CoreCommand::GetTaskLog { task_id } => self.emit_log(&task_id),
            CoreCommand::BrowserHello { version, browser } => {
                self.last_browser_hello = Some(std::time::Instant::now());
                self.publish(CoreEvent::BrowserStatus {
                    connected: true,
                    version: version.clone(),
                    browser: browser.clone(),
                    message: if browser.is_empty() {
                        "浏览器插件已连接".into()
                    } else {
                        format!("插件已连接 · {browser}")
                    },
                });
            }
            CoreCommand::SetSetting { key, .. } => {
                self.publish(CoreEvent::SettingsChanged { keys: vec![key] });
            }
            CoreCommand::GetTask { .. }
            | CoreCommand::ImportCurl { .. }
            | CoreCommand::CheckUpdate { .. }
            | CoreCommand::PlayTask { .. }
            | CoreCommand::CastTask { .. }
            | CoreCommand::PlayerControl { .. }
            | CoreCommand::DownloadUpdate
            | CoreCommand::InstallUpdate { .. }
            | CoreCommand::ProbeUrl { .. }
            | CoreCommand::RefreshTaskRequest { .. }
            | CoreCommand::ArmTaskRefresh { .. }
            | CoreCommand::DiscoverCastDevices { .. }
            | CoreCommand::CastToDevice { .. }
            | CoreCommand::ShareMedia { .. }
            | CoreCommand::OpenCompleted { .. }
            | CoreCommand::ConfirmPowerAction
            | CoreCommand::CancelPowerAction
            | CoreCommand::SaveSiteProfile { .. }
            | CoreCommand::ImportPaths { .. }
            | CoreCommand::ExportTasks { .. }
            | CoreCommand::HarvestPage { .. }
            | CoreCommand::ControlCast { .. }
            | CoreCommand::PresentHandoff { .. }
            | CoreCommand::ClearCompleted => {}
        }
        self.command_events.take().expect("command batch active")
    }

    pub fn snapshot(&self, task_id: &str) -> Option<&TaskSnapshot> {
        self.tasks.get(task_id).map(Arc::as_ref)
    }

    pub fn task_spec(&self, task_id: &str) -> Option<&TaskSpec> {
        self.specs.get(task_id).map(Arc::as_ref)
    }

    pub fn replace_spec(&mut self, task_id: &str, spec: TaskSpec) {
        self.replace_spec_inner(task_id, spec, false);
    }

    pub fn replace_spec_clearing_error(&mut self, task_id: &str, spec: TaskSpec) {
        self.replace_spec_inner(task_id, spec, true);
    }

    fn replace_spec_inner(&mut self, task_id: &str, spec: TaskSpec, clear_error: bool) {
        let updated = self
            .tasks
            .get_mut(task_id)
            .map(Arc::make_mut)
            .map(|snapshot| {
                snapshot.url = spec.url.clone();
                snapshot.request_method = spec.request_method.clone();
                snapshot.source_page_url = spec.source_page_url.clone();
                snapshot.speed_limit_kib = spec.speed_limit_kib;
                snapshot.max_workers = spec.concurrency;
                snapshot.mirror_status = pending_mirror_status(&spec.mirrors);
                if clear_error {
                    snapshot.error_code = None;
                    snapshot.error_message = None;
                    snapshot.error_stage.clear();
                    snapshot.error_url.clear();
                    snapshot.error_hint.clear();
                    snapshot.http_status = None;
                    snapshot.error_attempt = 0;
                }
                snapshot.clone()
            });
        self.specs.insert(task_id.to_string(), Arc::new(spec));
        if let Some(snapshot) = updated {
            self.publish(CoreEvent::TaskUpdated { snapshot });
        }
    }

    pub(crate) fn allocate_handoff_id(&mut self) -> String {
        loop {
            self.next_handoff += 1;
            let id = format!("handoff-{}", self.next_handoff);
            if !self.pending_handoffs.contains_key(&id)
                && !self.media_push_requests.contains_key(&id)
            {
                return id;
            }
        }
    }

    pub fn pending_handoff(&self, handoff_id: &str) -> Option<&ResourceOffer> {
        self.pending_handoffs.get(handoff_id)
    }

    pub fn take_pending_handoff(&mut self, handoff_id: &str) -> Option<ResourceOffer> {
        self.pending_handoffs.remove(handoff_id)
    }

    pub fn restore_pending_handoff(&mut self, offer: ResourceOffer) {
        if offer.handoff_id.trim().is_empty() {
            return;
        }
        self.pending_handoffs
            .insert(offer.handoff_id.clone(), offer);
    }

    pub fn restore_pending_media_push(&mut self, request: MediaPushRequest) {
        if request.id.trim().is_empty() || request.status != "pending" {
            return;
        }
        self.media_push_requests.insert(request.id.clone(), request);
    }

    pub fn list_tasks(&self) -> Vec<TaskSnapshot> {
        let mut tasks: Vec<_> = self
            .tasks
            .values()
            .map(|task| task.as_ref().clone())
            .collect();
        tasks.sort_by_key(|item| (item.queue_index, item.task_id.clone()));
        tasks
    }

    pub(crate) fn scheduler_task_flags(&self) -> (bool, bool) {
        let mut has_active = false;
        let mut has_queued = false;
        for task in self.tasks.values() {
            match task.status.as_str() {
                status if hls_protocol::status_is(status, hls_protocol::TaskStatus::is_running) => {
                    has_active = true;
                }
                "queued" => {
                    has_queued = true;
                }
                _ => {}
            }
            if has_active && has_queued {
                break;
            }
        }
        (has_active, has_queued)
    }

    pub(crate) fn transfer_summary(&self) -> (usize, u64) {
        let mut active_count = 0usize;
        let mut total_speed = 0u64;
        for task in self.tasks.values() {
            if hls_protocol::status_is(&task.status, hls_protocol::TaskStatus::is_running) {
                active_count += 1;
                total_speed = total_speed.saturating_add(task.speed_bytes_per_sec);
            }
        }
        (active_count, total_speed)
    }

    pub(crate) fn queue_has_live_work(&self, queue_id: &str) -> bool {
        self.tasks.values().any(|task| {
            task.queue_id == queue_id
                && hls_protocol::status_is(&task.status, hls_protocol::TaskStatus::is_live)
        })
    }

    pub fn events_after(&self, sequence: u64, limit: usize) -> Vec<EventEnvelope> {
        let start = self
            .events
            .partition_point(|item| item.sequence <= sequence);
        self.events
            .range(start..)
            .take(limit.max(1))
            .map(|item| item.as_ref().clone())
            .collect()
    }

    pub(crate) fn task_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<hls_protocol::TaskPage, String> {
        use std::ops::Bound::{Excluded, Unbounded};
        if after.is_some_and(|cursor| cursor.len() > 256) {
            return Err("任务分页游标无效".into());
        }
        let mut tasks = Vec::new();
        let mut bytes = 0;
        let mut next = None;
        // Stable IDs avoid a full clone/sort and remain valid after deletion of the cursor row.
        for (_, snapshot) in self
            .tasks
            .range((Excluded(after.unwrap_or_default().to_string()), Unbounded))
        {
            let size = serde_json::to_vec(snapshot.as_ref())
                .map_err(|error| error.to_string())?
                .len()
                + 1;
            if tasks.len() >= limit.clamp(1, 512)
                || bytes + size > hls_protocol::V7_PAGE_PAYLOAD_BUDGET
            {
                if tasks.is_empty() {
                    return Err("单个任务超过 IPC 分页大小限制".into());
                }
                next = tasks.last().map(|task: &TaskSnapshot| task.task_id.clone());
                break;
            }
            tasks.push(snapshot.as_ref().clone());
            bytes += size;
        }
        Ok(hls_protocol::TaskPage {
            tasks,
            next,
            sequence: self.sequence,
            browser_connected: self.browser_connected(),
        })
    }

    pub(crate) fn event_batch_after(
        &self,
        sequence: u64,
    ) -> Result<hls_protocol::EventBatch, String> {
        let oldest_available = self
            .events
            .front()
            .map_or(self.sequence, |item| item.sequence.saturating_sub(1));
        let resync_required = sequence < oldest_available || sequence > self.sequence;
        let mut batch = hls_protocol::EventBatch {
            events: Vec::new(),
            latest_sequence: self.sequence,
            resync_required,
        };
        if resync_required {
            return Ok(batch);
        }
        let start = self
            .events
            .partition_point(|item| item.sequence <= sequence);
        let mut bytes = 0;
        for event in self.events.range(start..).take(256) {
            let size = serde_json::to_vec(event.as_ref())
                .map_err(|error| error.to_string())?
                .len()
                + 1;
            if bytes + size > hls_protocol::V7_PAGE_PAYLOAD_BUDGET {
                if batch.events.is_empty() {
                    batch.resync_required = true;
                    return Ok(batch);
                }
                break;
            }
            batch.events.push(event.as_ref().clone());
            bytes += size;
        }
        Ok(batch)
    }

    pub fn latest_sequence(&self) -> u64 {
        self.sequence
    }

    pub fn browser_connected(&self) -> bool {
        // 插件每分钟发送心跳；连接状态仅属于当前进程，不能从旧事件恢复。
        self.last_browser_hello
            .is_some_and(|hello| hello.elapsed() < std::time::Duration::from_secs(150))
    }

    pub(crate) fn emit(&mut self, event: CoreEvent) -> Vec<EventEnvelope> {
        let before = self.sequence;
        self.publish(event);
        self.events_after(before, 4096)
    }

    fn create_task(&mut self, spec: TaskSpec) -> TaskSnapshot {
        self.next_task += 1;
        let task_id = format!("task-{}", self.next_task);
        let title = if spec.title.trim().is_empty() {
            crate::download_worker::provisional_task_name(&spec)
        } else {
            spec.title.clone()
        };
        let snapshot = TaskSnapshot {
            task_id: task_id.clone(),
            resource_kind: spec.resource_kind,
            status: if spec.start_paused {
                "paused"
            } else {
                "queued"
            }
            .into(),
            stage: "waiting".into(),
            title,
            filename: spec.filename.clone(),
            downloaded_bytes: 0,
            total_bytes: spec.expected_size,
            speed_bytes_per_sec: 0,
            eta_seconds: None,
            active_workers: 0,
            completed_ranges: 0,
            total_ranges: spec
                .expected_size
                .map(|bytes| bytes.div_ceil(8 * 1024 * 1024))
                .unwrap_or(0),
            playback_ready: false,
            is_live: matches!(spec.resource_kind, ResourceKind::Live),
            available_actions: Vec::new(),
            url: spec.url.clone(),
            error_code: None,
            error_message: None,
            error_stage: String::new(),
            error_url: String::new(),
            error_hint: String::new(),
            http_status: None,
            error_attempt: 0,
            queue_index: self.next_task as i64,
            queue_id: spec.queue_id.clone(),
            output_missing: false,
            output_path: std::path::Path::new(&spec.download_dir)
                .join(&spec.filename)
                .to_string_lossy()
                .into_owned(),
            connection_hint: String::new(),
            connection_parts: Vec::new(),
            log_tail: Vec::new(),
            speed_history: Vec::new(),
            mirror_status: pending_mirror_status(&spec.mirrors),
            request_method: spec.request_method.clone(),
            download_dir: spec.download_dir.clone(),
            speed_limit_kib: spec.speed_limit_kib,
            expected_checksum: spec.checksum.clone().unwrap_or_default(),
            checksum_algorithm: String::new(),
            checksum_actual: String::new(),
            checksum_verified: None,
            av_scan: None,
            max_workers: spec.concurrency,
            mirrors: spec.mirrors.clone(),
            scheduled_start_at: spec.scheduled_start_at.clone(),
            scheduled_stop_at: spec.scheduled_stop_at.clone(),
            source_page_url: spec.source_page_url.clone(),
            paused_by_schedule: false,
            crawl_source_name: if spec.crawl_resource_key.is_empty() {
                String::new()
            } else {
                crate::download_worker::safe_filename("", &spec.url)
            },
        };
        self.specs.insert(snapshot.task_id.clone(), Arc::new(spec));
        let mut snapshot = snapshot;
        snapshot.available_actions = legal_actions(&snapshot);
        self.tasks
            .insert(snapshot.task_id.clone(), Arc::new(snapshot.clone()));
        snapshot
    }

    fn accept_handoff(
        &mut self,
        handoff_id: &str,
        filename: &str,
        download_dir: &str,
        start_paused: bool,
        queue_id: &str,
        spec_override: Option<TaskSpec>,
    ) {
        let Some(offer) = self.pending_handoffs.remove(handoff_id) else {
            self.publish(CoreEvent::Error {
                code: "handoff_not_found".into(),
                message: "接管请求不存在或已过期".into(),
            });
            return;
        };
        let offer_url = offer.url.clone();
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
            filename.to_string()
        };
        let queue_id = queue_id.trim();
        let resource_key = if offer.local_source_path.is_some() {
            String::new()
        } else if offer.resource_key.trim().is_empty() {
            crate::http_engine::canonical_url_key(&offer.url)
        } else {
            offer.resource_key
        };
        let mut spec = TaskSpec {
            url: offer.url,
            resource_kind: offer.resource_kind,
            local_source_path: offer.local_source_path,
            title: if offer.title.trim().is_empty() {
                filename.clone()
            } else {
                offer.title
            },
            filename,
            mime_type: offer.mime_type,
            download_dir: download_dir.to_string(),
            start_paused,
            queue_id: if queue_id.is_empty() {
                crate::DEFAULT_QUEUE_ID.into()
            } else {
                queue_id.to_string()
            },
            request_method: offer.request_method,
            credential_ref: offer.credential_ref,
            replay_context_ref: offer.replay_context_ref,
            expected_size: (offer.audio_url.trim().is_empty() && offer.size > 0)
                .then_some(offer.size),
            preferred_bandwidth: offer.preferred_bandwidth,
            preferred_height: offer.preferred_height,
            preferred_variant_id: offer.preferred_variant_id.clone(),
            source_page_url: offer.source_page_url,
            audio_url: offer.audio_url,
            resource_key,
            ..Default::default()
        };
        if let Some(override_spec) = spec_override {
            merge_handoff_spec_override(&mut spec, &offer_url, override_spec);
        }
        let snapshot = self.create_task(spec);
        let task_id = snapshot.task_id.clone();
        self.publish(CoreEvent::TaskCreated { snapshot });
        self.publish(CoreEvent::HandoffResolved {
            handoff_id: handoff_id.to_string(),
            task_id: Some(task_id),
        });
    }

    pub(crate) fn defer_start_action(&mut self, task_id: &str, action: &str) {
        let updated = {
            let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) else {
                self.publish(CoreEvent::Error {
                    code: "task_not_found".into(),
                    message: format!("unknown task {task_id}"),
                });
                return;
            };
            if !matches!(action, "start" | "resume" | "retry")
                || !legal_actions(snapshot).iter().any(|item| item == action)
            {
                self.publish(CoreEvent::Error {
                    code: "illegal_task_action".into(),
                    message: format!("任务当前状态不允许操作: {action}"),
                });
                return;
            }
            snapshot.status = "queued".into();
            snapshot.output_missing = false;
            snapshot.paused_by_schedule = false;
            snapshot.stage = "waiting".into();
            snapshot.speed_bytes_per_sec = 0;
            snapshot.eta_seconds = None;
            snapshot.error_code = None;
            snapshot.error_message = None;
            snapshot.error_stage.clear();
            snapshot.error_url.clear();
            snapshot.error_hint.clear();
            snapshot.http_status = None;
            snapshot.error_attempt = 0;
            let line = format!(
                "queued waiting {}/{}",
                snapshot.downloaded_bytes,
                snapshot.total_bytes.unwrap_or(0)
            );
            append_snapshot_log(snapshot, line);
            snapshot.available_actions = legal_actions(snapshot);
            clear_inactive_telemetry(snapshot);
            snapshot.clone()
        };
        self.publish(CoreEvent::TaskUpdated { snapshot: updated });
    }

    fn reject_handoff(&mut self, handoff_id: &str) {
        if self.pending_handoffs.remove(handoff_id).is_none() {
            self.publish(CoreEvent::Error {
                code: "handoff_not_found".into(),
                message: "接管请求不存在或已过期".into(),
            });
            return;
        }
        self.publish(CoreEvent::HandoffResolved {
            handoff_id: handoff_id.to_string(),
            task_id: None,
        });
    }

    pub(crate) fn pause_for_schedule(&mut self, task_id: &str) {
        self.action_with_origin(task_id, "pause", true);
    }

    fn action(&mut self, task_id: &str, action: &str) {
        self.action_with_origin(task_id, action, false);
    }

    fn action_with_origin(&mut self, task_id: &str, action: &str, by_schedule: bool) {
        if action == "delete" {
            if let Some(snapshot) = self.tasks.get(task_id) {
                if !legal_actions(snapshot).iter().any(|item| item == "delete") {
                    self.publish(CoreEvent::Error {
                        code: "illegal_task_action".into(),
                        message: format!("任务当前状态不允许操作: {action}"),
                    });
                    return;
                }
            }
            if self.tasks.remove(task_id).is_some() {
                self.specs.remove(task_id);
                self.publish(CoreEvent::TaskDeleted {
                    task_id: task_id.to_string(),
                });
            }
            return;
        }
        let updated = {
            let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) else {
                self.publish(CoreEvent::Error {
                    code: "task_not_found".into(),
                    message: format!("unknown task {task_id}"),
                });
                return;
            };
            if !legal_actions(snapshot).iter().any(|item| item == action) {
                self.publish(CoreEvent::Error {
                    code: "illegal_task_action".into(),
                    message: format!("任务当前状态不允许操作: {action}"),
                });
                return;
            }
            if matches!(
                action,
                "start" | "resume" | "retry" | "finish" | "pause" | "cancel"
            ) {
                snapshot.paused_by_schedule = by_schedule && action == "pause";
            }
            match action {
                "start" | "resume" | "retry" => {
                    snapshot.status = "downloading".into();
                    snapshot.output_missing = false;
                    snapshot.stage = "transfer".into();
                    snapshot.error_code = None;
                    snapshot.error_message = None;
                    snapshot.error_stage.clear();
                    snapshot.error_url.clear();
                    snapshot.error_hint.clear();
                    snapshot.http_status = None;
                    snapshot.error_attempt = 0;
                    snapshot.available_actions = legal_actions(snapshot);
                    Some(snapshot.clone())
                }
                "finish" => {
                    snapshot.status = "merging".into();
                    snapshot.stage = "finishing_recording".into();
                    snapshot.speed_bytes_per_sec = 0;
                    snapshot.eta_seconds = None;
                    snapshot.available_actions = legal_actions(snapshot);
                    Some(snapshot.clone())
                }
                "pause" => {
                    snapshot.status = "paused".into();
                    snapshot.stage = "waiting".into();
                    snapshot.available_actions = legal_actions(snapshot);
                    clear_inactive_telemetry(snapshot);
                    Some(snapshot.clone())
                }
                "cancel" => {
                    snapshot.status = "canceled".into();
                    snapshot.stage = "finished".into();
                    snapshot.available_actions = legal_actions(snapshot);
                    clear_inactive_telemetry(snapshot);
                    Some(snapshot.clone())
                }
                _ => None,
            }
        };
        if let Some(snapshot) = updated {
            self.publish(CoreEvent::TaskUpdated { snapshot });
        } else {
            self.publish(CoreEvent::Error {
                code: "unknown_action".into(),
                message: format!("unknown task action {action}"),
            });
        }
    }

    fn place(&mut self, task_id: &str, before_id: &str) {
        let mut ordered = self.queue_task_ids(task_id);
        let Some(index) = ordered.iter().position(|id| id == task_id) else {
            return;
        };
        ordered.remove(index);
        let dest = if before_id == "^" {
            0
        } else if before_id.trim().is_empty() {
            ordered.len()
        } else {
            ordered
                .iter()
                .position(|id| id == before_id)
                .unwrap_or(ordered.len())
        };
        ordered.insert(dest.min(ordered.len()), task_id.to_string());
        self.apply_queue_order(&ordered);
    }

    fn queue_task_ids(&self, task_id: &str) -> Vec<String> {
        let Some(task) = self.tasks.get(task_id) else {
            return Vec::new();
        };
        let mut tasks: Vec<_> = self
            .tasks
            .values()
            .filter(|item| item.queue_id == task.queue_id)
            .collect();
        tasks.sort_by(|a, b| {
            a.queue_index
                .cmp(&b.queue_index)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
        tasks.into_iter().map(|item| item.task_id.clone()).collect()
    }

    fn apply_queue_order(&mut self, ordered: &[String]) {
        for (position, id) in ordered.iter().enumerate() {
            let next_index = (position as i64) + 1;
            if let Some(snapshot) = self.tasks.get_mut(id).map(Arc::make_mut) {
                if snapshot.queue_index == next_index {
                    continue;
                }
                snapshot.queue_index = next_index;
                let updated = snapshot.clone();
                self.publish(CoreEvent::TaskUpdated { snapshot: updated });
            }
        }
    }

    fn emit_log(&mut self, task_id: &str) {
        let lines = self
            .tasks
            .get(task_id)
            .map(|snapshot| snapshot.log_tail.clone())
            .unwrap_or_default();
        self.publish(CoreEvent::TaskLog {
            task_id: task_id.to_string(),
            lines,
        });
    }

    fn reorder(&mut self, task_id: &str, delta: i32) {
        if delta == 0 {
            return;
        }
        let mut ordered = self.queue_task_ids(task_id);
        let Some(index) = ordered.iter().position(|id| id == task_id) else {
            return;
        };
        let item = ordered.remove(index);
        let dest = (index as i64 + i64::from(delta)).clamp(0, ordered.len() as i64) as usize;
        ordered.insert(dest, item);
        self.apply_queue_order(&ordered);
    }

    fn assign_queue(&mut self, task_ids: &[String], queue_id: &str) {
        let queue_id = queue_id.trim();
        if queue_id.is_empty() {
            self.publish(CoreEvent::Error {
                code: "queue_id_missing".into(),
                message: "队列编号不能为空".into(),
            });
            return;
        }
        let mut next_index = self
            .tasks
            .values()
            .filter(|task| task.queue_id == queue_id)
            .map(|task| task.queue_index)
            .max()
            .unwrap_or(0);
        let mut updates = Vec::new();
        for task_id in task_ids {
            let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) else {
                continue;
            };
            next_index += 1;
            snapshot.queue_id = queue_id.to_string();
            snapshot.queue_index = next_index;
            if let Some(spec) = self.specs.get_mut(task_id).map(Arc::make_mut) {
                spec.queue_id = queue_id.to_string();
            }
            updates.push(snapshot.clone());
        }
        for snapshot in updates {
            self.publish(CoreEvent::TaskUpdated { snapshot });
        }
    }

    // 先生成单任务快照，持久化边界可在提交成功后再应用，避免复制整个运行态作回滚。
    pub(crate) fn progress_event(
        &self,
        task_id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bytes_per_sec: u64,
        stage: &str,
        status: &str,
    ) -> CoreEvent {
        let spec = self.specs.get(task_id).cloned();
        let updated = {
            let Some(mut snapshot) = self.snapshot(task_id).cloned() else {
                return CoreEvent::Error {
                    code: "task_not_found".into(),
                    message: format!("unknown task {task_id}"),
                };
            };
            // 文件事实（媒体分片计数、预览/可播放检查点、区间检查点）由运行中的 worker 在取锁前
            // 采集（`progress_facts`）；这里只查内存。未登记或过期时才按原方式就地采集。
            let facts = spec.as_ref().and_then(|spec| {
                let task_dir = crate::TaskPaths::task_dir_for(task_id, spec).ok()?;
                crate::progress_facts::fresh(&task_dir).or_else(|| {
                    crate::progress_facts::note_gathered_in_place();
                    crate::TaskPaths::for_task(task_id, spec)
                        .ok()
                        .map(|paths| crate::progress_facts::ProgressFacts::gather(&paths, spec))
                })
            });
            let stale_active_progress = match snapshot.status.as_str() {
                "canceled" | "cancelled" => !matches!(status, "canceled" | "cancelled"),
                "completed" | "done" => !matches!(status, "completed" | "done"),
                "merging" if snapshot.stage == "finishing_recording" => {
                    matches!(status, "recording" | "downloading")
                }
                "paused" | "failed" => {
                    hls_protocol::status_is(status, hls_protocol::TaskStatus::is_running)
                }
                _ => false,
            };
            let effective_status = if stale_active_progress {
                snapshot.status.clone()
            } else {
                status.to_string()
            };
            let effective_stage = if stale_active_progress {
                snapshot.stage.clone()
            } else {
                stage.to_string()
            };
            let effective_speed = if stale_active_progress {
                0
            } else {
                speed_bytes_per_sec
            };
            snapshot.downloaded_bytes = if stale_active_progress {
                if matches!(snapshot.status.as_str(), "canceled" | "cancelled") {
                    snapshot.downloaded_bytes
                } else {
                    snapshot.downloaded_bytes.max(downloaded_bytes)
                }
            } else {
                downloaded_bytes
            };
            snapshot.total_bytes = total_bytes.or(snapshot.total_bytes);
            snapshot.speed_bytes_per_sec = effective_speed;
            if effective_speed > 0 {
                snapshot.speed_history.push(effective_speed);
                if snapshot.speed_history.len() > 180 {
                    snapshot.speed_history.remove(0);
                }
            }
            snapshot.stage = effective_stage.clone();
            snapshot.status = effective_status.clone();
            if effective_status != "paused" {
                snapshot.paused_by_schedule = false;
            }
            if !stale_active_progress {
                if hls_protocol::status_is(&effective_status, hls_protocol::TaskStatus::is_live) {
                    snapshot.error_code = None;
                    snapshot.error_message = None;
                    snapshot.error_stage.clear();
                    snapshot.error_url.clear();
                    snapshot.error_hint.clear();
                    snapshot.http_status = None;
                } else if matches!(effective_status.as_str(), "completed" | "done") {
                    snapshot.error_code = None;
                    snapshot.error_message = None;
                    snapshot.error_stage.clear();
                    snapshot.error_url.clear();
                    snapshot.error_hint.clear();
                    snapshot.http_status = None;
                    snapshot.error_attempt = 0;
                }
            }
            if !stale_active_progress {
                if effective_status == "recording" {
                    snapshot.is_live = true;
                    if snapshot.resource_kind == ResourceKind::Hls {
                        snapshot.resource_kind = ResourceKind::Live;
                    }
                } else if effective_status == "downloading"
                    && snapshot.resource_kind == ResourceKind::Live
                {
                    snapshot.is_live = false;
                    snapshot.resource_kind = ResourceKind::Hls;
                }
            }
            snapshot.playback_ready = (matches!(effective_status.as_str(), "completed" | "done")
                && !snapshot.output_missing)
                || facts.as_ref().is_some_and(|facts| facts.playable);
            snapshot.completed_ranges =
                if snapshot.total_ranges > 0 && snapshot.total_bytes.unwrap_or(0) > 0 {
                    snapshot
                        .downloaded_bytes
                        .saturating_mul(snapshot.total_ranges)
                        .checked_div(snapshot.total_bytes.unwrap_or(1))
                        .unwrap_or(0)
                        .min(snapshot.total_ranges)
                } else {
                    0
                };
            if let Some(facts) = facts {
                if let Some((completed, total)) = facts.media_counts {
                    snapshot.completed_ranges = completed;
                    snapshot.total_ranges = total;
                }
                if let Some((ranges, active)) = facts.ranges {
                    let downloading =
                        matches!(effective_status.as_str(), "downloading" | "recording");
                    let (parts, active_workers) = paint_from_ranges(
                        ranges,
                        active,
                        snapshot.downloaded_bytes,
                        snapshot.total_bytes.unwrap_or(0),
                        downloading,
                    );
                    if !parts.is_empty() {
                        let (workers, completed, total, hint) = summarize(&parts);
                        snapshot.active_workers = active_workers.max(workers);
                        snapshot.completed_ranges = completed;
                        snapshot.total_ranges = total.max(1);
                        snapshot.connection_hint = hint;
                        snapshot.connection_parts = parts;
                    }
                }
            }
            if matches!(effective_status.as_str(), "completed" | "done") {
                snapshot.completed_ranges = snapshot.total_ranges;
                snapshot.active_workers = 0;
            }
            if snapshot.connection_hint.is_empty() {
                snapshot.connection_hint = if snapshot.total_ranges > 0 {
                    format!(
                        "{} 连接 · {}/{} 分段",
                        snapshot.active_workers, snapshot.completed_ranges, snapshot.total_ranges
                    )
                } else if snapshot.active_workers > 0 {
                    format!("{} 连接", snapshot.active_workers)
                } else {
                    String::new()
                };
            }
            let line = format!(
                "{} {} {}/{}",
                effective_status,
                effective_stage,
                snapshot.downloaded_bytes,
                snapshot.total_bytes.unwrap_or(0)
            );
            append_snapshot_log(&mut snapshot, line);
            snapshot.available_actions = legal_actions(&snapshot);
            snapshot.eta_seconds = match (snapshot.total_bytes, effective_speed) {
                (Some(total), speed) if speed > 0 && total > snapshot.downloaded_bytes => {
                    Some((total - snapshot.downloaded_bytes) / speed)
                }
                _ => None,
            };
            clear_inactive_telemetry(&mut snapshot);
            snapshot
        };
        CoreEvent::TaskProgress { snapshot: updated }
    }

    pub(crate) fn commit_progress(&mut self, event: CoreEvent) {
        if let CoreEvent::TaskProgress { snapshot } = &event {
            self.tasks
                .insert(snapshot.task_id.clone(), Arc::new(snapshot.clone()));
        }
        self.publish(event);
    }

    pub fn report_failure(&mut self, task_id: &str, failure: TaskFailure) {
        let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) else {
            return;
        };
        if matches!(
            snapshot.status.as_str(),
            "canceled" | "cancelled" | "completed" | "done"
        ) {
            return;
        }
        let failure_line = format!(
            "failed {} {} {}",
            failure.stage, failure.code, failure.message
        );
        snapshot.status = "failed".into();
        snapshot.paused_by_schedule = false;
        snapshot.speed_bytes_per_sec = 0;
        if !failure.stage.trim().is_empty() {
            snapshot.stage = failure.stage.clone();
        }
        snapshot.error_code = (!failure.code.trim().is_empty()).then_some(failure.code);
        snapshot.error_message = (!failure.message.trim().is_empty()).then_some(failure.message);
        snapshot.error_stage = failure.stage;
        snapshot.error_url = failure.url;
        snapshot.error_hint = failure.hint;
        snapshot.http_status = failure.http_status;
        snapshot.error_attempt = failure.attempt;
        append_snapshot_log(snapshot, failure_line);
        snapshot.available_actions = vec!["retry".into(), "delete".into()];
        clear_inactive_telemetry(snapshot);
        let updated = snapshot.clone();
        self.publish(CoreEvent::TaskUpdated { snapshot: updated });
    }

    pub fn mark_output_missing(&mut self, task_id: &str, missing: bool) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            if snapshot.output_missing != missing {
                snapshot.output_missing = missing;
                snapshot.playback_ready = !missing;
                snapshot.available_actions = legal_actions(snapshot);
                let updated = snapshot.clone();
                self.publish(CoreEvent::TaskUpdated { snapshot: updated });
            }
        }
    }

    pub fn set_task_filename(&mut self, task_id: &str, filename: String) {
        if filename.trim().is_empty() {
            return;
        }
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            if snapshot.filename != filename {
                if snapshot.title == snapshot.filename
                    || self
                        .specs
                        .get(task_id)
                        .is_some_and(|spec| spec.title.trim().is_empty())
                {
                    snapshot.title = filename.clone();
                }
                snapshot.filename = filename;
                let updated = snapshot.clone();
                self.publish(CoreEvent::TaskUpdated { snapshot: updated });
            }
        }
    }

    pub fn set_output_path(&mut self, task_id: &str, path: String) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            if snapshot.output_path != path {
                if let Some(filename) = std::path::Path::new(&path)
                    .file_name()
                    .and_then(|name| name.to_str())
                {
                    if snapshot.title == snapshot.filename
                        || self
                            .specs
                            .get(task_id)
                            .is_some_and(|spec| spec.title.trim().is_empty())
                    {
                        snapshot.title = filename.to_string();
                    }
                    snapshot.filename = filename.to_string();
                }
                snapshot.output_path = path;
                let updated = snapshot.clone();
                self.publish(CoreEvent::TaskUpdated { snapshot: updated });
            }
        }
    }

    pub fn set_checksum_result(
        &mut self,
        task_id: &str,
        algorithm: String,
        actual: String,
        verified: bool,
    ) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            snapshot.checksum_algorithm = algorithm;
            snapshot.checksum_actual = actual;
            snapshot.checksum_verified = Some(verified);
            let updated = snapshot.clone();
            self.publish(CoreEvent::TaskUpdated { snapshot: updated });
        }
    }

    pub fn set_av_scan_result(&mut self, task_id: &str, result: AvScanStatus) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            snapshot.av_scan = Some(result);
            let updated = snapshot.clone();
            self.publish(CoreEvent::TaskUpdated { snapshot: updated });
        }
    }

    pub fn set_mirror_result(&mut self, task_id: &str, statuses: Vec<MirrorStatus>) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            snapshot.mirror_status = statuses;
            let updated = snapshot.clone();
            self.publish(CoreEvent::TaskUpdated { snapshot: updated });
        }
    }

    fn publish(&mut self, event: CoreEvent) {
        self.sequence += 1;
        let envelope = EventEnvelope {
            sequence: self.sequence,
            event,
        };
        if let Some(batch) = &mut self.command_events {
            batch.push(envelope.clone());
        }
        self.events.push_back(Arc::new(envelope));
        while self.events.len() > 4096 {
            self.events.pop_front();
        }
    }
}

fn append_snapshot_log(snapshot: &mut TaskSnapshot, line: String) {
    if snapshot.log_tail.last() != Some(&line) {
        snapshot.log_tail.push(line);
    }
    if snapshot.log_tail.len() > 128 {
        let extra = snapshot.log_tail.len() - 128;
        snapshot.log_tail.drain(0..extra);
    }
}

pub(crate) fn legal_actions(snapshot: &TaskSnapshot) -> Vec<String> {
    match snapshot.status.to_ascii_lowercase().as_str() {
        "queued" => vec![
            "start".into(),
            "pause".into(),
            "cancel".into(),
            "delete".into(),
            "queue_up".into(),
            "queue_top".into(),
            "queue_down".into(),
            "queue_bottom".into(),
        ],
        // Open HTTP-FLV streams cannot resume from the previous byte offset.
        "recording" if snapshot.is_live && snapshot.resource_kind == ResourceKind::File => {
            vec!["finish".into(), "cancel".into(), "delete".into()]
        }
        "recording" if snapshot.is_live => {
            vec![
                "finish".into(),
                "pause".into(),
                "cancel".into(),
                "delete".into(),
            ]
        }
        status if hls_protocol::status_is(status, hls_protocol::TaskStatus::is_running) => {
            vec!["pause".into(), "cancel".into(), "delete".into()]
        }
        "paused" => vec![
            "resume".into(),
            "cancel".into(),
            "delete".into(),
            "queue_up".into(),
            "queue_down".into(),
        ],
        "failed" | "canceled" => vec!["retry".into(), "delete".into()],
        "completed" | "done" if snapshot.output_missing => vec!["retry".into(), "delete".into()],
        "completed" | "done" => completed_actions(snapshot),
        _ => Vec::new(),
    }
}

fn completed_actions(snapshot: &TaskSnapshot) -> Vec<String> {
    let extension = snapshot
        .filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    let mut actions = vec!["open".into(), "open_folder".into()];
    if crate::media_ext::EXECUTABLE_EXTENSIONS.contains(&extension.as_str()) {
        actions.push("launch".into());
    }
    let media_kind = matches!(
        snapshot.resource_kind,
        ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live
    );
    // 播放动作表与分类文件夹表是两张**有意不同**的表，都在 media_ext.rs；
    // 图片/mpd 归媒体文件夹但没有播放语义。
    let media_file = crate::media_ext::MEDIA_PLAYABLE_EXTENSIONS.contains(&extension.as_str());
    if media_kind || media_file {
        actions.push("play".into());
        actions.push("cast".into());
    }
    actions.push("retry".into());
    actions.push("delete".into());
    actions
}
fn pending_mirror_status(mirrors: &[String]) -> Vec<MirrorStatus> {
    mirrors
        .iter()
        .map(|url| MirrorStatus {
            url: url.clone(),
            state: "pending".into(),
            ..MirrorStatus::default()
        })
        .collect()
}

pub(crate) fn merge_handoff_spec_override(
    spec: &mut TaskSpec,
    offer_url: &str,
    override_spec: TaskSpec,
) {
    let offer_trimmed = offer_url.trim();
    let override_trimmed = override_spec.url.trim();
    let has_explicit_url = !override_trimmed.is_empty();
    if has_explicit_url {
        let same_url = override_trimmed == offer_trimmed;
        let from_origin = crate::credentials::request_origin(offer_trimmed);
        let to_origin = crate::credentials::request_origin(override_trimmed);
        if from_origin.is_empty() || to_origin.is_empty() || from_origin != to_origin {
            spec.headers
                .retain(|key, _| !crate::credentials::sensitive_header_name(key));
            spec.credential_ref = None;
            spec.replay_context_ref = None;
            spec.body_path.clear();
            spec.request_method = "GET".into();
        }
        if !same_url {
            spec.audio_url.clear();
            spec.expected_size = None;
            spec.local_source_path = None;
            spec.resource_key = crate::http_engine::canonical_url_key(override_trimmed);
            spec.url = override_trimmed.to_string();
            spec.preferred_bandwidth = override_spec.preferred_bandwidth;
            spec.preferred_height = override_spec.preferred_height;
            spec.preferred_variant_id = override_spec.preferred_variant_id;
            spec.preferred_audio = override_spec.preferred_audio;
        } else {
            if override_spec.preferred_bandwidth > 0 {
                spec.preferred_bandwidth = override_spec.preferred_bandwidth;
            }
            if override_spec.preferred_height > 0 {
                spec.preferred_height = override_spec.preferred_height;
            }
            if !override_spec.preferred_variant_id.trim().is_empty() {
                spec.preferred_variant_id = override_spec.preferred_variant_id;
            } else if override_spec.preferred_bandwidth > 0 || override_spec.preferred_height > 0 {
                spec.preferred_variant_id.clear();
            }
            if !override_spec.preferred_audio.trim().is_empty() {
                spec.preferred_audio = override_spec.preferred_audio;
            }
        }
        spec.resource_kind = override_spec.resource_kind;
        if !override_spec.request_method.trim().is_empty() {
            spec.request_method = override_spec.request_method;
        }
    } else {
        if override_spec.resource_kind != ResourceKind::File {
            spec.resource_kind = override_spec.resource_kind;
        }
        if !override_spec.request_method.trim().is_empty()
            && !override_spec.request_method.eq_ignore_ascii_case("GET")
        {
            spec.request_method = override_spec.request_method;
        }
        if override_spec.preferred_bandwidth > 0 {
            spec.preferred_bandwidth = override_spec.preferred_bandwidth;
        }
        if override_spec.preferred_height > 0 {
            spec.preferred_height = override_spec.preferred_height;
        }
        if !override_spec.preferred_variant_id.trim().is_empty() {
            spec.preferred_variant_id = override_spec.preferred_variant_id;
        } else if override_spec.preferred_bandwidth > 0 || override_spec.preferred_height > 0 {
            spec.preferred_variant_id.clear();
        }
        if !override_spec.preferred_audio.trim().is_empty() {
            spec.preferred_audio = override_spec.preferred_audio;
        }
    }
    for (k, v) in override_spec.headers {
        spec.headers.insert(k, v);
    }
    if !override_spec.body_path.trim().is_empty() {
        spec.body_path = override_spec.body_path;
    }
    if override_spec.concurrency > 0 {
        spec.concurrency = override_spec.concurrency;
    }
    if override_spec.speed_limit_kib > 0 {
        spec.speed_limit_kib = override_spec.speed_limit_kib;
    }
    if override_spec
        .checksum
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        spec.checksum = override_spec.checksum;
    }
    if !override_spec.mirrors.is_empty() {
        spec.mirrors = override_spec.mirrors;
    }
    if !override_spec.proxy.trim().is_empty() {
        spec.proxy = override_spec.proxy;
    }
    if !override_spec.scheduled_start_at.trim().is_empty() {
        spec.scheduled_start_at = override_spec.scheduled_start_at;
    }
    if !override_spec.scheduled_stop_at.trim().is_empty() {
        spec.scheduled_stop_at = override_spec.scheduled_stop_at;
    }
}

fn clear_inactive_telemetry(snapshot: &mut TaskSnapshot) {
    if matches!(snapshot.status.as_str(), "downloading" | "recording") {
        return;
    }
    snapshot.speed_bytes_per_sec = 0;
    snapshot.eta_seconds = None;
    snapshot.active_workers = 0;
    let completed = matches!(snapshot.status.as_str(), "completed" | "done");
    if completed {
        snapshot.completed_ranges = snapshot.total_ranges;
        if !snapshot.connection_parts.is_empty()
            && snapshot
                .total_bytes
                .is_some_and(|total| total > 0 && snapshot.downloaded_bytes >= total)
        {
            let (parts, _) = paint_from_ranges(
                vec![(0, snapshot.downloaded_bytes)],
                Vec::new(),
                snapshot.downloaded_bytes,
                snapshot.downloaded_bytes,
                false,
            );
            if !parts.is_empty() {
                let (_, done, total, hint) = summarize(&parts);
                snapshot.completed_ranges = done;
                snapshot.total_ranges = total.max(1);
                snapshot.connection_hint = hint;
                snapshot.connection_parts = parts;
                return;
            }
        }
    }
    if !snapshot.connection_parts.is_empty() {
        for part in &mut snapshot.connection_parts {
            if completed {
                part.state = "done".into();
            } else if part.state != "done" {
                let span = part.end.saturating_sub(part.start).saturating_add(1);
                part.state = if part.done >= span {
                    "done".into()
                } else {
                    "queued".into()
                };
            }
        }
        let (_, done, total, hint) = summarize(&snapshot.connection_parts);
        snapshot.completed_ranges = done;
        snapshot.total_ranges = total.max(1);
        snapshot.connection_hint = hint;
    } else if snapshot.total_ranges > 0 {
        snapshot.connection_hint = format!(
            "0 连接 · {}/{} 分段",
            snapshot.completed_ranges, snapshot.total_ranges
        );
    } else {
        snapshot.connection_hint.clear();
    }
}

#[cfg(test)]
mod tests;
