//! Scheduling.

use super::*;

/// 谁发起的批量暂停：决定是否连 queued 一起暂停、是否打定时暂停标记。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PauseReason {
    /// 用户“全部暂停”。
    User,
    /// 全局定时停止。
    Schedule,
    /// 退出/升级检查点：只停运行中的任务。
    Shutdown,
}

impl CoreCoordinator {
    pub(super) fn worker_is_active(&self, task_id: &str) -> Result<bool, String> {
        Ok(self
            .active
            .lock()
            .map_err(|_| "v7 worker registry poisoned".to_string())?
            .contains(task_id))
    }

    pub(super) fn cancel_and_wait(&self, task_id: &str) -> Result<(), String> {
        if !self.worker_is_active(task_id)? {
            return Ok(());
        }
        let can_cancel = self
            .lock()?
            .snapshot(task_id)
            .is_some_and(|task| task.available_actions.iter().any(|item| item == "cancel"));
        if can_cancel {
            self.dispatch_inner(CoreCommand::TaskAction {
                task_id: task_id.to_string(),
                action: "cancel".into(),
            })?;
        }
        self.wait_for_worker_stop(task_id)
    }

    pub(super) fn wait_for_worker_stop(&self, task_id: &str) -> Result<(), String> {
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
}

impl CoreCoordinator {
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
            if hls_protocol::status_is(&task.status, hls_protocol::TaskStatus::is_running) {
                let spec = self.lock()?.task_spec(&task.task_id).cloned();
                let paths = spec
                    .as_ref()
                    .and_then(|spec| TaskPaths::for_task(&task.task_id, spec).ok());
                let marker = paths
                    .as_ref()
                    .filter(|paths| paths.task_dir().join("published.path").is_file());
                // 曾经发布但无法确认归属时暂停，避免自动恢复覆盖同名文件。
                let status = if resume && marker.is_none() {
                    "queued"
                } else {
                    "paused"
                };
                let published = if let Some(paths) = marker {
                    let identity = self.lock()?.store().output_identity(&task.task_id)?;
                    if identity.is_none() {
                        // 继续下载会清除发布标记，保留旧任务曾发布过但归属未知的状态。
                        self.lock()?
                            .store()
                            .save_output_identity(&task.task_id, "")?;
                    }
                    identity
                        .as_deref()
                        .and_then(|id| published_output_on_disk(paths, id))
                } else {
                    None
                };
                if let Some(published) = published {
                    let size = fs::metadata(&published).ok().map(|meta| meta.len());
                    let mut core = self.lock()?;
                    core.set_output_path(&task.task_id, published.to_string_lossy().into_owned())?;
                    core.handle(CoreCommand::UpdateProgress {
                        task_id: task.task_id.clone(),
                        downloaded_bytes: size.unwrap_or(task.downloaded_bytes),
                        total_bytes: size.or(task.total_bytes),
                        speed_bytes_per_sec: 0,
                        stage: "finished".into(),
                        status: "completed".into(),
                    })?;
                    continue;
                }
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

    /// 用户“全部暂停”（托盘）：暂停运行与排队任务，不打定时标记。
    pub fn pause_active_tasks(&self) -> Result<(), String> {
        self.pause_tasks(PauseReason::User).map(|_| ())
    }

    /// 全局定时停止：暂停运行与排队任务，并标记为定时暂停，供定时开始恢复。
    pub(crate) fn pause_tasks_for_schedule(&self) -> Result<(), String> {
        self.pause_tasks(PauseReason::Schedule).map(|_| ())
    }

    /// 用户“全部继续”（托盘）：恢复所有暂停的任务。
    pub fn resume_paused_tasks(&self) -> Result<(), String> {
        self.resume_tasks(false)
    }

    /// 全局定时开始：只恢复被定时停止/队列窗口暂停的任务，用户手动暂停的保持暂停。
    pub(crate) fn resume_schedule_paused_tasks(&self) -> Result<(), String> {
        self.resume_tasks(true)
    }

    fn resume_tasks(&self, only_schedule_paused: bool) -> Result<(), String> {
        if self.update_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let paused_ids: Vec<String> = self
            .lock()?
            .tasks()
            .into_iter()
            .filter(|task| {
                task.status == "paused" && (!only_schedule_paused || task.paused_by_schedule)
            })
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
    // 用户/定时暂停同时暂停 queued；退出检查点只停运行中的任务。
    pub(super) fn pause_tasks(&self, reason: PauseReason) -> Result<Vec<String>, String> {
        let include_queued = reason != PauseReason::Shutdown;
        let by_schedule = reason == PauseReason::Schedule;
        let mut core = self.lock()?;
        let mut tasks = core.tasks();
        tasks.sort_by_key(|task| task.status != "queued");
        let mut interrupted = Vec::new();
        for task in tasks {
            let running =
                hls_protocol::status_is(&task.status, hls_protocol::TaskStatus::is_running);
            let has_worker = self.worker_is_active(&task.task_id)?;
            let interrupted_task = running || (task.status == "queued" && has_worker);
            if !interrupted_task && !(include_queued && task.status == "queued") {
                continue;
            }
            self.stop_task_locked(&mut core, &task, has_worker, by_schedule)?;
            if interrupted_task {
                interrupted.push(task.task_id);
            }
        }
        Ok(interrupted)
    }

    /// Stops one task while the Core lock is held: writes the worker control first,
    /// then commits the transition. A scheduler stop marks the pause as scheduled.
    fn stop_task_locked(
        &self,
        core: &mut PersistentCore,
        task: &crate::TaskSnapshot,
        has_worker: bool,
        by_schedule: bool,
    ) -> Result<(), String> {
        let stop_action = if is_unpausable_live_file(task) {
            "finish"
        } else {
            "pause"
        };
        if has_worker {
            if let Some(spec) = core.task_spec(&task.task_id) {
                let paths = TaskPaths::for_task(&task.task_id, spec)?;
                clear_internal_teardown_control(&paths.control);
                paths.set_control(stop_action)?;
            }
        }
        if by_schedule && stop_action == "pause" {
            core.pause_for_schedule(&task.task_id)?;
        } else {
            core.handle(CoreCommand::TaskAction {
                task_id: task.task_id.clone(),
                action: stop_action.into(),
            })?;
        }
        Ok(())
    }

    pub(crate) fn pause_tasks_outside_schedule(&self) -> Result<(), String> {
        if self.update_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let profiles = self.settings()?.queue_profiles;
        let mut core = self.lock()?;
        for task in core.tasks() {
            if task_schedule_stop_due(&task, &profiles) {
                let has_worker = self.worker_is_active(&task.task_id)?;
                self.stop_task_locked(&mut core, &task, has_worker, true)?;
            }
        }
        Ok(())
    }

    /// 退出/升级被取消（检查点落盘失败、安装器启动失败）：把为退出写入库的恢复意图
    /// 回写成运行态的真实快照，再撤销“正在准备退出”，Core 恢复正常调度。
    pub(super) fn abort_prepared_shutdown(&self, tracked: Vec<String>) -> Result<(), String> {
        let rollback = self.lock().and_then(|mut core| {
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
        self.update_shutdown.store(false, Ordering::SeqCst);
        rollback
    }

    pub(super) fn prepare_for_update_tracking(
        &self,
        timeout: Duration,
    ) -> Result<Vec<String>, String> {
        self.update_shutdown.store(true, Ordering::SeqCst);
        // 退出不等于用户暂停全部队列；仅记住这次主动停止的运行任务。
        let interrupted = match self.pause_tasks(PauseReason::Shutdown) {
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
}

impl CoreCoordinator {
    pub(super) fn revert_unspawned_downloading_locked(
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

    pub(super) fn revert_unspawned_downloading(&self, task_id: &str) -> Result<(), String> {
        if self.is_task_deleting(task_id)? {
            return Ok(());
        }
        let mut core = self.lock()?;
        self.revert_unspawned_downloading_locked(&mut core, task_id)
    }

    pub(super) fn spawn(&self, task_id: String) -> Result<(), String> {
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
                !crate::net_policy::task_schedule_open(
                    &spec.scheduled_start_at,
                    &spec.scheduled_stop_at,
                )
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
                if let Err(error) =
                    TaskPaths::for_task(&task_id, spec).and_then(|paths| paths.prepare_start())
                {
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
        let coordinator = self.clone();
        let registration = super::worker::WorkerRegistration::for_registered(
            task_id.clone(),
            Arc::clone(&self.active),
        );
        let worker_id = task_id.clone();
        thread::Builder::new()
            .name(format!("download-{task_id}"))
            .spawn(move || coordinator.run_worker(worker_id, registration))
            .map_err(|error| {
                let _ = self.revert_unspawned_downloading(&task_id);
                format!("无法启动下载线程: {error}")
            })?;
        Ok(())
    }
}

pub(super) fn load_queue_profiles(store: &crate::CoreStore) -> Result<Vec<QueueProfile>, String> {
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

pub(super) fn task_schedule_allowed(task: &crate::TaskSnapshot) -> bool {
    crate::net_policy::task_schedule_open(&task.scheduled_start_at, &task.scheduled_stop_at)
}

pub(super) fn is_unpausable_live_file(task: &crate::TaskSnapshot) -> bool {
    task.status == "recording" && task.is_live && task.resource_kind == crate::ResourceKind::File
}

pub(super) fn task_schedule_stop_due(
    task: &crate::TaskSnapshot,
    profiles: &[QueueProfile],
) -> bool {
    hls_protocol::status_is(&task.status, hls_protocol::TaskStatus::is_running)
        && (crate::net_policy::task_schedule_stop_hit(
            &task.scheduled_start_at,
            &task.scheduled_stop_at,
        ) || profiles.iter().any(|profile| {
            profile.id == task.queue_id
                && profile.enabled
                && profile.schedule_enabled
                && !queue_profile_allowed(profile)
        }))
}

pub(super) fn maybe_schedule_power(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<(), String> {
    let Some((action, title)) = power_action_decision(core, task_id, spec)? else {
        return Ok(());
    };
    if crate::power_action::pending().is_some() {
        return Ok(());
    }
    let recheck_core = Arc::clone(core);
    let recheck_task = task_id.to_string();
    let recheck_spec = spec.clone();
    crate::power_action::schedule_with_title(&action, &title, 30, move || {
        let due = power_action_still_due(&recheck_core, &recheck_task, &recheck_spec);
        if !due {
            if let Ok(mut guard) = recheck_core.lock() {
                let _ = guard.emit(CoreEvent::PowerActionCleared {
                    message: "倒计时期间有新的下载任务，已取消完成后电源动作".into(),
                });
            }
        }
        due
    })?;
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

/// The completion power action this finished task triggers, if any: its own armed
/// action, or its queue's action once the queue drained successfully.
fn power_action_decision(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<Option<(String, String)>, String> {
    if crate::power_action::is_armed(&spec.completion_action) {
        let title = if spec.filename.trim().is_empty() {
            spec.url.clone()
        } else {
            spec.filename.clone()
        };
        return Ok(Some((spec.completion_action.clone(), title)));
    }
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
    Ok(queue_completion_decision_for_batch(
        &guard.tasks(),
        &profiles,
        spec_for_queue,
        disrupted,
    ))
}

/// Re-checked when the countdown ends: the trigger still holds, the task is still
/// completed, and nothing was started or queued meanwhile.
fn power_action_still_due(
    core: &Arc<Mutex<PersistentCore>>,
    task_id: &str,
    spec: &TaskSpec,
) -> bool {
    if !matches!(power_action_decision(core, task_id, spec), Ok(Some(_))) {
        return false;
    }
    core.lock().is_ok_and(|guard| {
        guard
            .snapshot(task_id)
            .is_some_and(|task| matches!(task.status.as_str(), "completed" | "done"))
            && !guard.tasks().iter().any(|task| {
                hls_protocol::status_is(&task.status, hls_protocol::TaskStatus::is_live)
            })
    })
}

pub(super) fn queue_completion_decision_for_batch(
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

/// Batch-aware queue drain check used at runtime by `maybe_schedule_power`:
/// requires at least one completed/done task and zero active/queued tasks, and
/// blocks if any task in the current run (`batch_disrupted`) is still failed or
/// canceled. Historical unrelated `paused`, `failed`, or `canceled` tasks from
/// earlier runs do not silently block completion power actions.
pub(super) fn queue_is_successfully_drained_for_batch(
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
