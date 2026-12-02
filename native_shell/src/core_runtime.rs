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
            // 单任务查询：发布 TaskUpdated（复用 snapshot()，TaskSnapshot 本来就是独立类型）。
            // 注意 snapshot() 借的是 &self，publish() 要 &mut self，所以先 cloned() 拿到owned。
            CoreCommand::GetTask { task_id } => {
                if let Some(snapshot) = self.snapshot(&task_id).cloned() {
                    self.publish(CoreEvent::TaskUpdated { snapshot });
                } else {
                    self.publish(CoreEvent::Error {
                        code: "task_not_found".into(),
                        message: format!("unknown task {task_id}"),
                    });
                }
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
                    self.next_handoff += 1;
                    offer.handoff_id = format!("handoff-{}", self.next_handoff);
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
            CoreCommand::ImportCurl { .. }
            | CoreCommand::CheckUpdate { .. }
            | CoreCommand::PlayTask { .. }
            | CoreCommand::CastTask { .. }
            | CoreCommand::PlayerControl { .. }
            | CoreCommand::DownloadUpdate
            | CoreCommand::InstallUpdate { .. }
            | CoreCommand::ProbeUrl { .. }
            | CoreCommand::RefreshTaskRequest { .. }
            | CoreCommand::ArmTaskRefresh { .. }
            | CoreCommand::ProbeTorrent { .. }
            | CoreCommand::SelectTorrentFiles { .. }
            | CoreCommand::GetTaskTorrentFiles { .. }
            | CoreCommand::SetTaskTorrentFiles { .. }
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
            | CoreCommand::PresentHandoff { .. } => {}
            CoreCommand::ClearCompleted => self.clear_completed(),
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
        self.next_handoff += 1;
        format!("handoff-{}", self.next_handoff)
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
                "downloading" | "recording" | "merging" | "checking" | "parsing" => {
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
            if matches!(
                task.status.as_str(),
                "downloading" | "recording" | "merging" | "checking" | "parsing"
            ) {
                active_count += 1;
                total_speed = total_speed.saturating_add(task.speed_bytes_per_sec);
            }
        }
        (active_count, total_speed)
    }

    pub(crate) fn queue_has_live_work(&self, queue_id: &str) -> bool {
        self.tasks.values().any(|task| {
            task.queue_id == queue_id
                && matches!(
                    task.status.as_str(),
                    "queued"
                        | "downloading"
                        | "recording"
                        | "merging"
                        | "checking"
                        | "parsing"
                        | "processing"
                )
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
            peer_count: 0,
            seed_count: 0,
            uploaded_bytes: 0,
            upload_speed_bytes_per_sec: 0,
            eta_seconds: None,
            active_workers: 0,
            completed_ranges: 0,
            total_ranges: if spec.resource_kind == ResourceKind::Torrent {
                spec.torrent_piece_count
            } else {
                spec.expected_size
                    .map(|bytes| bytes.div_ceil(8 * 1024 * 1024))
                    .unwrap_or(0)
            },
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

    fn action(&mut self, task_id: &str, action: &str) {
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
            match action {
                "start" | "resume" | "retry" => {
                    snapshot.status = "downloading".into();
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
                "paused" | "failed" => matches!(
                    status,
                    "downloading" | "recording" | "merging" | "checking" | "parsing"
                ),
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
            if !stale_active_progress {
                if matches!(
                    effective_status.as_str(),
                    "queued" | "downloading" | "recording" | "merging" | "checking" | "parsing"
                ) {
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

    fn clear_completed(&mut self) {
        let ids: Vec<String> = self
            .tasks
            .values()
            .filter(|task| matches!(task.status.as_str(), "completed" | "done"))
            .map(|task| task.task_id.clone())
            .collect();
        for task_id in ids {
            self.action(&task_id, "delete");
        }
    }

    pub fn mark_output_missing(&mut self, task_id: &str, missing: bool) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            if snapshot.output_missing != missing {
                snapshot.output_missing = missing;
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

    pub fn set_torrent_telemetry(
        &mut self,
        task_id: &str,
        peer_count: u32,
        seed_count: u32,
        uploaded_bytes: u64,
        upload_speed_bytes_per_sec: u64,
    ) {
        if let Some(snapshot) = self.tasks.get_mut(task_id).map(Arc::make_mut) {
            let transferring = matches!(snapshot.status.as_str(), "downloading" | "recording");
            let next_upload_speed = if transferring {
                upload_speed_bytes_per_sec
            } else {
                0
            };
            if snapshot.peer_count == peer_count
                && snapshot.seed_count == seed_count
                && snapshot.uploaded_bytes == uploaded_bytes
                && snapshot.upload_speed_bytes_per_sec == next_upload_speed
            {
                return;
            }
            snapshot.peer_count = peer_count;
            snapshot.seed_count = seed_count;
            snapshot.uploaded_bytes = uploaded_bytes;
            snapshot.upload_speed_bytes_per_sec = next_upload_speed;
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
        "downloading" | "recording" | "merging" | "checking" | "parsing" => {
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
                .retain(|key, _| !crate::download_worker::sensitive_header_name(key));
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
    snapshot.upload_speed_bytes_per_sec = 0;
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
mod tests {
    #[test]
    fn bulk_queue_assignment_returns_all_changes_after_history_rolls_over() {
        let ids: Vec<_> = (0..4097).map(|i| format!("task-{i}")).collect();
        let snapshots = ids.iter().map(|id| TaskSnapshot {
            task_id: id.clone(),
            ..Default::default()
        });
        let mut runtime = CoreRuntime::from_state(snapshots, [], 0);
        let updates = runtime.handle(CoreCommand::AssignQueue {
            task_ids: ids,
            queue_id: "batch".into(),
        });
        assert_eq!(updates.len(), 4097);
        assert_eq!(updates[0].sequence, 1);
        assert_eq!(updates.last().unwrap().sequence, 4097);
        assert!(runtime.event_batch_after(0).unwrap().resync_required);
    }

    #[test]
    fn oversized_first_event_requests_resync() {
        let mut runtime = CoreRuntime::new();
        runtime.emit(CoreEvent::Toast {
            level: "info".into(),
            message: "x".repeat(hls_protocol::V7_PAGE_PAYLOAD_BUDGET),
        });
        let batch = runtime.event_batch_after(0).unwrap();
        assert!(batch.resync_required);
        assert!(batch.events.is_empty());
        assert_eq!(batch.latest_sequence, 1);
    }

    #[test]
    fn unnamed_tasks_have_provisional_names_without_pinning_the_output_filename() {
        for (url, expected) in [
            ("https://example.test/slow.bin?token=secret", "slow.bin"),
            (
                "magnet:?xt=urn:btih:abcdef&dn=My+payload.bin",
                "My payload.bin",
            ),
            ("magnet:?bad", "torrent"),
            ("", "download"),
        ] {
            let mut runtime = super::CoreRuntime::new();
            let snapshot = runtime.create_task(crate::TaskSpec {
                url: url.into(),
                ..Default::default()
            });
            assert_eq!(snapshot.title, expected);
            assert!(snapshot.filename.is_empty());
            assert!(runtime
                .task_spec(&snapshot.task_id)
                .unwrap()
                .filename
                .is_empty());
            runtime.set_task_filename(&snapshot.task_id, "resolved.bin".into());
            let renamed = runtime.snapshot(&snapshot.task_id).unwrap();
            assert_eq!(renamed.filename, "resolved.bin");
            assert_eq!(renamed.title, "resolved.bin");
            assert!(renamed.output_path.is_empty());
            runtime.set_task_filename(&snapshot.task_id, String::new());
            assert_eq!(
                runtime.snapshot(&snapshot.task_id).unwrap().title,
                "resolved.bin"
            );
            runtime.set_output_path(&snapshot.task_id, "final.bin".into());
            assert_eq!(
                runtime.snapshot(&snapshot.task_id).unwrap().title,
                "final.bin"
            );
        }
        let mut runtime = super::CoreRuntime::new();
        let snapshot = runtime.create_task(crate::TaskSpec {
            url: "https://example.test/slow.bin".into(),
            filename: "chosen.bin".into(),
            title: "Custom title".into(),
            ..Default::default()
        });
        assert_eq!(snapshot.filename, "chosen.bin");
        runtime.set_task_filename(&snapshot.task_id, "resolved.bin".into());
        assert_eq!(
            runtime.snapshot(&snapshot.task_id).unwrap().title,
            "Custom title"
        );
    }

    #[test]
    fn browser_connection_expires_and_is_not_restored_from_persisted_sequence() {
        let mut runtime = super::CoreRuntime::new();
        assert!(!runtime.browser_connected());
        runtime.handle(crate::CoreCommand::BrowserHello {
            version: "7.0.3".into(),
            browser: "Firefox".into(),
        });
        assert!(runtime.browser_connected());
        let restored = super::CoreRuntime::from_state([], [], runtime.latest_sequence());
        assert!(!restored.browser_connected());
        runtime.last_browser_hello =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(151));
        assert!(!runtime.browser_connected());
    }

    #[test]
    fn get_task_returns_single_task_snapshot() {
        // 协议层此前没有"按 task_id 查单个任务"，UI 只能拉全量快照；
        // 千任务库里全量约 1.4MB。这里锁住 GetTask 的行为。
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        let events = runtime.handle(CoreCommand::GetTask {
            task_id: "task-1".into(),
        });
        assert!(
            events
                .iter()
                .any(|e| matches!(&e.event, CoreEvent::TaskUpdated { .. })),
            "GetTask 对已存在的任务应回 TaskUpdated，实际 {:?}",
            events.iter().map(|e| &e.event).collect::<Vec<_>>()
        );
        let missing = runtime.handle(CoreCommand::GetTask {
            task_id: "no-such-task".into(),
        });
        assert!(
            missing.iter().any(|e| matches!(&e.event,
            CoreEvent::Error { code, .. } if code == "task_not_found")),
            "GetTask 对不存在的任务应回 task_not_found"
        );
    }

    use super::*;

    #[test]
    fn task_pages_bound_encoded_bytes_and_keep_deleted_cursor_valid() {
        let snapshots = (0..140).map(|index| TaskSnapshot {
            task_id: format!("task-{index:04}"),
            title: "媒".repeat(12_000),
            ..Default::default()
        });
        let mut runtime = CoreRuntime::from_state(snapshots, [], 10);
        let first = runtime.task_page(None, 128).unwrap();
        assert!(!first.tasks.is_empty());
        assert!(
            first.tasks.len() < 128,
            "byte limit must apply before the row limit"
        );
        let cursor = first.next.clone().unwrap();
        let frame = hls_protocol::encode_message(&hls_protocol::CorePipeResponse::TaskPage {
            request_id: 1,
            page: first.clone(),
        })
        .unwrap();
        assert!(frame.len() <= hls_protocol::V7_PIPE_MAX_FRAME + 4);
        runtime.tasks.remove(&cursor);
        let rest = runtime.task_page(Some(&cursor), 512).unwrap();
        assert!(rest.tasks.iter().all(|task| task.task_id > cursor));
        assert_eq!(first.tasks.len() + rest.tasks.len(), 140);
        runtime.tasks.clear();
        runtime.tasks.insert(
            "task-large".into(),
            Arc::new(TaskSnapshot {
                task_id: "task-large".into(),
                title: "x".repeat(hls_protocol::V7_PIPE_MAX_FRAME),
                ..Default::default()
            }),
        );
        assert!(runtime.task_page(None, 128).is_err());
    }

    #[test]
    fn event_batch_reports_ring_loss_and_restarted_history() {
        let mut runtime = CoreRuntime::new();
        for _ in 0..4100 {
            runtime.emit(CoreEvent::Ready {
                protocol: "test".into(),
                version: 1,
            });
        }
        let stale = runtime.event_batch_after(0).unwrap();
        assert!(stale.resync_required);
        assert!(stale.events.is_empty());
        let oldest = runtime.events.front().unwrap().sequence;
        let available = runtime.event_batch_after(oldest - 1).unwrap();
        assert!(!available.resync_required);
        assert_eq!(available.events[0].sequence, oldest);
        let restored = CoreRuntime::from_state([], [], runtime.latest_sequence());
        assert!(restored.event_batch_after(oldest).unwrap().resync_required);
        assert!(
            !restored
                .event_batch_after(restored.latest_sequence())
                .unwrap()
                .resync_required
        );
        assert!(
            restored
                .event_batch_after(restored.latest_sequence() + 1)
                .unwrap()
                .resync_required
        );
    }

    #[test]
    fn create_paused_does_not_enter_the_schedulable_queue() {
        let mut runtime = CoreRuntime::new();
        let mut spec = task();
        spec.start_paused = true;
        let events = runtime.handle(CoreCommand::CreateTask { spec });
        assert!(events.iter().any(
            |e| matches!(&e.event,CoreEvent::TaskCreated {snapshot} if snapshot.status=="paused")
        ));
        assert!(runtime.list_tasks().iter().all(|t| t.status != "queued"));
    }

    fn task() -> TaskSpec {
        TaskSpec {
            url: "https://example.test/file.bin".into(),
            resource_kind: ResourceKind::File,
            title: "Demo".into(),
            filename: "demo.bin".into(),
            download_dir: "".into(),
            request_method: "GET".into(),
            credential_ref: None,
            replay_context_ref: None,
            concurrency: 8,
            checksum: None,
            expected_size: None,
            etag: String::new(),
            last_modified: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn rollback_checkpoint_isolated_from_task_changes_and_event_ring_rollover() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        for index in 0..4096 {
            runtime.emit(CoreEvent::Toast {
                level: "info".into(),
                message: index.to_string(),
            });
        }
        let checkpoint = runtime.clone();
        let old_tasks = checkpoint.list_tasks();
        let old_spec = checkpoint.task_spec("task-1").unwrap().clone();
        let old_events = checkpoint.events_after(0, 4096);

        runtime.assign_queue(&["task-1".into()], "night");
        let mut spec = runtime.task_spec("task-1").unwrap().clone();
        spec.url = "https://example.test/new.bin".into();
        runtime.replace_spec("task-1", spec);
        runtime.set_output_path("task-1", "updated.bin".into());

        assert_eq!(checkpoint.list_tasks(), old_tasks);
        assert_eq!(checkpoint.task_spec("task-1"), Some(&old_spec));
        assert_eq!(checkpoint.events_after(0, 4096), old_events);
        assert_eq!(runtime.task_spec("task-1").unwrap().queue_id, "night");
        assert_eq!(
            runtime.snapshot("task-1").unwrap().output_path,
            "updated.bin"
        );
        let delta = runtime.events_after(checkpoint.latest_sequence(), 2);
        assert_eq!(delta.len(), 2);
        assert_eq!(delta[0].sequence, checkpoint.latest_sequence() + 1);
        assert_eq!(delta[1].sequence, checkpoint.latest_sequence() + 2);
        assert!(runtime
            .events_after(runtime.latest_sequence(), 256)
            .is_empty());
    }

    #[test]
    fn task_lifecycle_is_shared_with_ui() {
        let mut runtime = CoreRuntime::new();
        let created = runtime.handle(CoreCommand::CreateTask { spec: task() });
        let task_id = match &created[0].event {
            CoreEvent::TaskCreated { snapshot } => snapshot.task_id.clone(),
            other => panic!("unexpected event: {other:?}"),
        };
        runtime.handle(CoreCommand::TaskAction {
            task_id: task_id.clone(),
            action: "start".into(),
        });
        assert_eq!(runtime.snapshot(&task_id).unwrap().status, "downloading");
        runtime.handle(CoreCommand::TaskAction {
            task_id: task_id.clone(),
            action: "pause".into(),
        });
        assert_eq!(runtime.snapshot(&task_id).unwrap().status, "paused");
    }

    #[test]
    fn progress_uses_work_directory_and_keeps_worker_count_separate_from_painted_parts() {
        let root =
            std::env::temp_dir().join(format!("hls-v7-runtime-progress-{}", std::process::id()));
        let spec = TaskSpec {
            download_dir: root.join("downloads").to_string_lossy().into_owned(),
            work_dir: root.join("staging").to_string_lossy().into_owned(),
            ..task()
        };
        let paths = crate::TaskPaths::for_task("task-1", &spec).unwrap();
        paths.prepare().unwrap();
        std::fs::write(
            paths.progress.with_file_name("native-engine.ranges.json"),
            r#"{"ranges":[[0,3]]}"#,
        )
        .unwrap();
        std::fs::write(
            paths.progress.with_file_name("native-engine.active.json"),
            r#"{"ranges":[[4,6],[6,8]]}"#,
        )
        .unwrap();
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec });
        runtime.handle(CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 4,
            total_bytes: Some(16),
            speed_bytes_per_sec: 1,
            stage: "transfer".into(),
            status: "downloading".into(),
        });
        let snapshot = runtime.snapshot("task-1").unwrap();
        assert_eq!(snapshot.active_workers, 2);
        assert_eq!(snapshot.completed_ranges, 1);
        assert_eq!(snapshot.total_ranges, 3);
        assert_eq!(snapshot.connection_parts[1].state, "active");
        assert_eq!(snapshot.connection_parts[1].start, 4);
        assert_eq!(snapshot.connection_parts[1].end, 7);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legal_actions_follow_state_and_completed_output_type() {
        let mut active = TaskSnapshot {
            status: "recording".into(),
            ..TaskSnapshot::default()
        };
        assert_eq!(legal_actions(&active), vec!["pause", "cancel", "delete"]);

        active.status = "queued".into();
        let queued = legal_actions(&active);
        assert!(queued.iter().any(|action| action == "pause"));
        assert!(queued.iter().any(|action| action == "cancel"));

        active.status = "completed".into();
        active.filename = "movie.mp4".into();
        let media = legal_actions(&active);
        assert!(media.iter().any(|action| action == "open_folder"));
        assert!(media.iter().any(|action| action == "play"));
        assert!(!media.iter().any(|action| action == "launch"));

        active.filename = "setup.exe".into();
        let executable = legal_actions(&active);
        assert!(executable.iter().any(|action| action == "launch"));
        assert!(!executable.iter().any(|action| action == "play"));

        active.output_missing = true;
        assert_eq!(legal_actions(&active), vec!["retry", "delete"]);
    }

    #[test]
    fn structured_failure_survives_snapshot_and_retry_clears_it() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.report_failure(
            "task-1",
            TaskFailure {
                code: "HTTP_404".into(),
                message: "HTTP 404".into(),
                stage: "transfer".into(),
                url: "https://example.test/missing.bin?token=secret".into(),
                hint: "重新识别资源".into(),
                http_status: Some(404),
                attempt: 2,
            },
        );
        let failed = runtime.snapshot("task-1").unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.stage, "transfer");
        assert_eq!(failed.error_code.as_deref(), Some("HTTP_404"));
        assert_eq!(failed.error_message.as_deref(), Some("HTTP 404"));
        assert_eq!(failed.http_status, Some(404));
        assert_eq!(failed.error_attempt, 2);

        runtime.handle(CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "retry".into(),
        });
        let retrying = runtime.snapshot("task-1").unwrap();
        assert_eq!(retrying.status, "downloading");
        assert!(retrying.error_code.is_none());
        assert!(retrying.error_message.is_none());
        assert!(retrying.error_stage.is_empty());
        assert!(retrying.error_url.is_empty());
        assert!(retrying.error_hint.is_empty());
        assert!(retrying.http_status.is_none());
        assert_eq!(retrying.error_attempt, 0);
    }

    #[test]
    fn late_recording_progress_cannot_reopen_a_finished_recording() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        let progress = |stage: &str, status: &str| CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 32,
            total_bytes: None,
            speed_bytes_per_sec: 3,
            stage: stage.into(),
            status: status.into(),
        };
        runtime.handle(progress("transfer", "recording"));
        let active = runtime.snapshot("task-1").unwrap();
        assert!(active.available_actions.iter().any(|a| a == "finish"));
        if active.resource_kind == ResourceKind::File {
            assert!(!active.available_actions.iter().any(|a| a == "pause"));
        }
        runtime.handle(CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "finish".into(),
        });
        runtime.handle(progress("transfer", "recording"));
        let saving = runtime.snapshot("task-1").unwrap();
        assert_eq!(saving.status, "merging");
        assert!(!saving
            .available_actions
            .iter()
            .any(|action| action == "finish"));
        runtime.handle(progress("merging", "merging"));
        runtime.handle(progress("finished", "completed"));
        assert_eq!(runtime.snapshot("task-1").unwrap().status, "completed");
    }

    #[test]
    fn late_active_progress_cannot_overwrite_a_paused_task() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "start".into(),
        });
        runtime.handle(CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 100,
            total_bytes: Some(1_000),
            speed_bytes_per_sec: 50,
            stage: "transfer".into(),
            status: "downloading".into(),
        });
        runtime.handle(CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "pause".into(),
        });

        runtime.handle(CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 120,
            total_bytes: Some(1_000),
            speed_bytes_per_sec: 50,
            stage: "transfer".into(),
            status: "downloading".into(),
        });

        let paused = runtime.snapshot("task-1").unwrap();
        assert_eq!(paused.status, "paused");
        assert_eq!(paused.stage, "waiting");
        assert_eq!(paused.downloaded_bytes, 120);
        assert_eq!(paused.speed_bytes_per_sec, 0);
        assert!(paused
            .available_actions
            .iter()
            .any(|action| action == "resume"));
        assert!(!paused
            .available_actions
            .iter()
            .any(|action| action == "pause"));

        runtime.handle(CoreCommand::TaskAction {
            task_id: "task-1".into(),
            action: "resume".into(),
        });
        runtime.handle(CoreCommand::UpdateProgress {
            task_id: "task-1".into(),
            downloaded_bytes: 140,
            total_bytes: Some(1_000),
            speed_bytes_per_sec: 50,
            stage: "transfer".into(),
            status: "downloading".into(),
        });
        assert_eq!(runtime.snapshot("task-1").unwrap().status, "downloading");
    }

    #[test]
    fn media_push_resolution_accepts_only_one_terminal_result() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::RequestMediaPush {
            request: MediaPushRequest {
                id: "push-1".into(),
                push_kind: "cast".into(),
                url: "https://example.test/media.mp4".into(),
                title: "Demo".into(),
                status: "pending".into(),
                message: String::new(),
                location: String::new(),
                credential_ref: None,
                mime_type: String::new(),
                created_at_ms: 1,
            },
        });

        let invalid = runtime.handle(CoreCommand::ResolveMediaPush {
            request_id: "push-1".into(),
            status: "pending".into(),
            message: "not terminal".into(),
            location: String::new(),
        });
        assert!(invalid.iter().any(|event| matches!(
            &event.event,
            CoreEvent::Error { code, .. } if code == "media_push_status_invalid"
        )));
        assert_eq!(
            runtime.media_push_requests.get("push-1").unwrap().status,
            "pending"
        );

        let failed = runtime.handle(CoreCommand::ResolveMediaPush {
            request_id: "push-1".into(),
            status: "failed".into(),
            message: "receiver failed".into(),
            location: String::new(),
        });
        assert!(failed.iter().any(|event| matches!(
            &event.event,
            CoreEvent::MediaPushResolved { request }
                if request.id == "push-1" && request.status == "failed"
        )));
        assert!(!runtime.media_push_requests.contains_key("push-1"));

        let late_success = runtime.handle(CoreCommand::ResolveMediaPush {
            request_id: "push-1".into(),
            status: "done".into(),
            message: "late success".into(),
            location: "http://127.0.0.1:9978".into(),
        });
        assert!(late_success.iter().any(|event| matches!(
            &event.event,
            CoreEvent::Error { code, .. } if code == "media_push_not_found"
        )));
        assert!(!late_success
            .iter()
            .any(|event| matches!(event.event, CoreEvent::MediaPushResolved { .. })));
    }

    #[test]
    fn reorder_swaps_adjacent_queue_index() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        let tasks = runtime.list_tasks();
        assert_eq!(tasks[0].task_id, "task-1");
        runtime.handle(CoreCommand::ReorderQueue {
            task_id: "task-1".into(),
            delta: 1,
        });
        let tasks = runtime.list_tasks();
        assert_eq!(tasks[0].task_id, "task-2");
        assert_eq!(tasks[1].task_id, "task-1");
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::ReorderQueue {
            task_id: "task-2".into(),
            delta: 2,
        });
        let tasks = runtime.list_tasks();
        assert_eq!(
            tasks
                .iter()
                .map(|item| item.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["task-1", "task-3", "task-2"]
        );
        for (delta, expected) in [(i32::MAX, "task-1"), (i32::MIN, "task-3")] {
            runtime.handle(CoreCommand::ReorderQueue {
                task_id: "task-3".into(),
                delta,
            });
            assert_eq!(runtime.list_tasks()[0].task_id, expected);
        }
    }

    #[test]
    fn place_queue_moves_to_top_and_bottom() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::PlaceQueue {
            task_id: "task-1".into(),
            before_id: "^".into(),
        });
        let tasks = runtime.list_tasks();
        assert_eq!(tasks[0].task_id, "task-1");
        runtime.handle(CoreCommand::PlaceQueue {
            task_id: "task-1".into(),
            before_id: String::new(),
        });
        let tasks = runtime.list_tasks();
        assert_eq!(tasks.last().unwrap().task_id, "task-1");
    }

    #[test]
    fn assign_queue_updates_snapshot_and_spec_then_reorders_inside_destination() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        runtime.handle(CoreCommand::CreateTask { spec: task() });

        let events = runtime.handle(CoreCommand::AssignQueue {
            task_ids: vec!["task-1".into(), "task-3".into()],
            queue_id: "night-media".into(),
        });
        assert_eq!(runtime.snapshot("task-1").unwrap().queue_id, "night-media");
        assert_eq!(runtime.task_spec("task-3").unwrap().queue_id, "night-media");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.event, CoreEvent::TaskUpdated { .. }))
                .count(),
            2
        );

        runtime.handle(CoreCommand::ReorderQueue {
            task_id: "task-3".into(),
            delta: -1,
        });
        assert!(
            runtime.snapshot("task-3").unwrap().queue_index
                < runtime.snapshot("task-1").unwrap().queue_index
        );
        assert_eq!(
            runtime.snapshot("task-2").unwrap().queue_id,
            crate::DEFAULT_QUEUE_ID
        );
    }

    #[test]
    fn blank_queue_assignment_is_rejected_without_mutating_tasks() {
        let mut runtime = CoreRuntime::new();
        runtime.handle(CoreCommand::CreateTask { spec: task() });
        let events = runtime.handle(CoreCommand::AssignQueue {
            task_ids: vec!["task-1".into()],
            queue_id: "  ".into(),
        });
        assert_eq!(
            runtime.snapshot("task-1").unwrap().queue_id,
            crate::DEFAULT_QUEUE_ID
        );
        assert!(events.iter().any(|event| matches!(
            &event.event,
            CoreEvent::Error { code, .. } if code == "queue_id_missing"
        )));
    }

    #[test]
    fn accept_handoff_creates_task_and_reject_drops_offer() {
        let mut runtime = CoreRuntime::new();
        let events = runtime.handle(CoreCommand::OfferResource {
            offer: ResourceOffer {
                url: "https://cdn.test/setup.exe".into(),
                resource_kind: ResourceKind::File,
                local_source_path: None,
                owner: "tab:1".into(),
                evidence: vec!["download_item".into()],
                confidence: 0.9,
                source_page_url: "https://site.test/".into(),
                credential_ref: None,
                replay_context_ref: None,
                request_method: "GET".into(),
                handoff_id: "handoff-ui".into(),
                filename: "setup.exe".into(),
                title: "Setup".into(),
                mime_type: "application/vnd.microsoft.portable-executable".into(),
                size: 1024,
                preferred_bandwidth: 2_500_000,
                preferred_height: 720,
                preferred_variant_id: "v2".into(),
                audio_url: String::new(),
                resource_key: String::new(),
            },
        });
        assert!(matches!(events[0].event, CoreEvent::HandoffOffered { .. }));
        let accepted = runtime.handle(CoreCommand::AcceptHandoff {
            handoff_id: "handoff-ui".into(),
            filename: "installer.exe".into(),
            download_dir: String::new(),
            allow_duplicate: false,
            trusted_ui: false,
            start_paused: false,
            queue_id: String::new(),
            spec_override: None,
        });
        assert!(matches!(accepted[0].event, CoreEvent::TaskCreated { .. }));
        match &accepted[1].event {
            CoreEvent::HandoffResolved {
                handoff_id,
                task_id,
            } => {
                assert_eq!(handoff_id, "handoff-ui");
                assert_eq!(task_id.as_deref(), Some("task-1"));
            }
            other => panic!("expected HandoffResolved, got {other:?}"),
        }
        assert_eq!(runtime.list_tasks()[0].filename, "installer.exe");
        assert_eq!(
            runtime.task_spec("task-1").unwrap().preferred_bandwidth,
            2_500_000
        );
        assert_eq!(runtime.task_spec("task-1").unwrap().preferred_height, 720);
        assert_eq!(
            runtime.task_spec("task-1").unwrap().preferred_variant_id,
            "v2"
        );
        assert_eq!(
            runtime.task_spec("task-1").unwrap().mime_type,
            "application/vnd.microsoft.portable-executable"
        );
        runtime.handle(CoreCommand::OfferResource {
            offer: ResourceOffer {
                url: "https://cdn.test/other.bin".into(),
                handoff_id: "handoff-reject".into(),
                filename: "other.bin".into(),
                ..Default::default()
            },
        });
        let rejected = runtime.handle(CoreCommand::RejectHandoff {
            handoff_id: "handoff-reject".into(),
            suppress_site_kind: false,
        });
        match &rejected[0].event {
            CoreEvent::HandoffResolved {
                handoff_id,
                task_id,
            } => {
                assert_eq!(handoff_id, "handoff-reject");
                assert!(task_id.is_none());
            }
            other => panic!("expected HandoffResolved, got {other:?}"),
        }
        assert!(runtime.pending_handoff("handoff-ui").is_none());
        assert!(runtime.pending_handoff("handoff-reject").is_none());
    }

    #[test]
    fn event_cursor_is_monotonic_and_bounded() {
        let mut runtime = CoreRuntime::new();
        for _ in 0..5000 {
            runtime.handle(CoreCommand::Ping);
        }
        assert!(runtime.events_after(0, 10).len() <= 10);
        assert!(runtime.latest_sequence() >= 5000);
        assert!(runtime.events.len() <= 4096);
    }

    #[test]
    fn merge_handoff_spec_override_clears_stale_variant_id_on_same_url_quality_change() {
        let offer_url = "https://cdn.example.test/live/master.m3u8";
        let mut base = TaskSpec {
            url: offer_url.into(),
            resource_kind: ResourceKind::Hls,
            preferred_bandwidth: 5_000_000,
            preferred_height: 1080,
            preferred_variant_id: "1080p/index.m3u8".into(),
            ..Default::default()
        };
        // Unprobed editor submission (bandwidth=0, height=0, variant_id="") keeps original offer variant.
        merge_handoff_spec_override(
            &mut base,
            offer_url,
            TaskSpec {
                url: offer_url.into(),
                resource_kind: ResourceKind::Hls,
                ..Default::default()
            },
        );
        assert_eq!(base.preferred_variant_id, "1080p/index.m3u8");
        assert_eq!(base.preferred_height, 1080);

        // Probed HLS variant selection on same URL emits empty `preferred_variant_id` with new height/bandwidth;
        // stale `preferred_variant_id` must be cleared so `hls::select_variant_for` honors 480p.
        merge_handoff_spec_override(
            &mut base,
            offer_url,
            TaskSpec {
                url: offer_url.into(),
                resource_kind: ResourceKind::Hls,
                preferred_bandwidth: 1_200_000,
                preferred_height: 480,
                preferred_variant_id: String::new(),
                ..Default::default()
            },
        );
        assert!(base.preferred_variant_id.is_empty());
        assert_eq!(base.preferred_height, 480);
        assert_eq!(base.preferred_bandwidth, 1_200_000);
    }

    #[test]
    fn inactive_transitions_clear_stale_speed_eta_workers_active_parts_and_bt_rates() {
        let seed_snapshot = TaskSnapshot {
            task_id: "task-1".into(),
            title: "archive.bin".into(),
            filename: "archive.bin".into(),
            url: "https://cdn.example.test/archive.bin".into(),
            resource_kind: ResourceKind::Torrent,
            status: "downloading".into(),
            stage: "transfer".into(),
            downloaded_bytes: 256,
            total_bytes: Some(1024),
            speed_bytes_per_sec: 128,
            eta_seconds: Some(6),
            active_workers: 2,
            completed_ranges: 1,
            total_ranges: 2,
            connection_hint: "0B-256B 已完成 · 256B-512B 传输中".into(),
            connection_parts: vec![
                hls_protocol::ConnectionPart {
                    start: 0,
                    end: 255,
                    done: 256,
                    state: "done".into(),
                },
                hls_protocol::ConnectionPart {
                    start: 256,
                    end: 1023,
                    done: 0,
                    state: "active".into(),
                },
            ],
            ..Default::default()
        };
        let seed_spec = TaskSpec {
            url: "https://cdn.example.test/archive.bin".into(),
            resource_kind: ResourceKind::Torrent,
            ..Default::default()
        };
        let mut runtime =
            CoreRuntime::from_state([seed_snapshot], [("task-1".into(), seed_spec)], 1);
        let task_id = "task-1";
        runtime.set_torrent_telemetry(task_id, 6, 2, 4096, 512);
        let active = runtime.snapshot(task_id).unwrap();
        assert_eq!(active.speed_bytes_per_sec, 128);
        assert_eq!(active.eta_seconds, Some(6));
        assert!(active.active_workers > 0);
        assert!(active.connection_parts.iter().any(|p| p.state == "active"));
        assert!(active.connection_hint.contains("传输中"));
        assert_eq!(active.peer_count, 6);
        assert_eq!(active.seed_count, 2);
        assert_eq!(active.upload_speed_bytes_per_sec, 512);

        runtime.handle(CoreCommand::TaskAction {
            task_id: task_id.into(),
            action: "pause".into(),
        });
        let paused = runtime.snapshot(task_id).unwrap();
        assert_eq!(paused.status, "paused");
        assert_eq!(paused.speed_bytes_per_sec, 0);
        assert_eq!(paused.eta_seconds, None);
        assert_eq!(paused.active_workers, 0);
        assert!(paused.connection_parts.iter().all(|p| p.state != "active"));
        assert!(!paused.connection_hint.contains("传输中"));
        assert_eq!(paused.upload_speed_bytes_per_sec, 0);
        assert_eq!(paused.uploaded_bytes, 4096);

        // Late worker telemetry after pause must not resurrect active upload rate.
        runtime.set_torrent_telemetry(task_id, 9, 4, 8192, 1024);
        let after_late = runtime.snapshot(task_id).unwrap();
        assert_eq!(after_late.upload_speed_bytes_per_sec, 0);
        assert_eq!(after_late.uploaded_bytes, 8192);

        // Resume then fail: report_failure must also clear ETA, workers, active parts, and BT upload rate.
        runtime.handle(CoreCommand::TaskAction {
            task_id: task_id.into(),
            action: "resume".into(),
        });
        let resumed_ev =
            runtime.progress_event(task_id, 512, Some(1024), 64, "transfer", "downloading");
        runtime.commit_progress(resumed_ev);
        runtime.set_torrent_telemetry(task_id, 4, 1, 8192, 256);
        runtime.report_failure(
            task_id,
            TaskFailure {
                code: "network_error".into(),
                message: "connection reset".into(),
                stage: "transfer".into(),
                url: "https://cdn.example.test/archive.bin".into(),
                hint: String::new(),
                http_status: None,
                attempt: 1,
            },
        );
        let failed = runtime.snapshot(task_id).unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.speed_bytes_per_sec, 0);
        assert_eq!(failed.eta_seconds, None);
        assert_eq!(failed.active_workers, 0);
        assert!(failed.connection_parts.iter().all(|p| p.state != "active"));
        assert!(!failed.connection_hint.contains("传输中"));
        assert_eq!(failed.upload_speed_bytes_per_sec, 0);
        assert_eq!(failed.uploaded_bytes, 8192);
    }
}
