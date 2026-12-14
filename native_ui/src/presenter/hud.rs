//! Hud.

use crate::*;

pub(crate) fn is_processing_status(status: &str) -> bool {
    hls_client::status_is(status, hls_client::TaskStatus::is_processing)
}

/// 悬浮进度条只跟随真正在传输或本地处理的任务（解析阶段不弹）。
pub(crate) fn task_is_active(status: &str) -> bool {
    hls_client::status_is(status, |s| s.is_transferring() || s.is_processing())
}

/// HUD title: what the task is doing plus the percentage, e.g. "正在下载 · 42%", "已暂停 · 42%",
/// or the local processing stage ("合并中"). The status line below never repeats these words.
pub(crate) fn format_progress_headline(snapshot: &TaskSnapshot, progress_known: bool) -> String {
    if is_processing_status(&snapshot.status) {
        return hls_client::TaskStatus::parse(&snapshot.status)
            .map_or("本地处理中", |status| status.label())
            .to_owned();
    }
    let state = if snapshot.status == "failed" {
        return "下载失败".into();
    } else if snapshot.status == "paused" {
        "已暂停"
    } else if snapshot.is_live {
        "正在录制"
    } else {
        "正在下载"
    };
    if progress_known {
        let percent = (task_progress(snapshot) * 100.0).floor() as u32;
        format!("{state} · {percent}%")
    } else {
        state.to_owned()
    }
}

/// One-line HUD status: "downloaded / total · speed · remaining". Paused drops speed and
/// remaining time; local processing shows the elapsed time instead (the stage is in the title).
pub(crate) fn format_progress_status_line(
    snapshot: &TaskSnapshot,
    processing_elapsed: Option<u64>,
) -> String {
    let downloaded = format_bytes(snapshot.downloaded_bytes);
    if is_processing_status(&snapshot.status) {
        return match processing_elapsed {
            Some(seconds) => format!("{downloaded} · 已用时 {}", format_clock(seconds)),
            None => downloaded,
        };
    }
    let size = match snapshot.total_bytes.filter(|total| *total > 0) {
        Some(total) => format!("{downloaded} / {}", format_bytes(total)),
        None if !snapshot.is_live && snapshot.total_ranges > 0 => format!(
            "{downloaded} · 分片 {}/{}",
            snapshot.completed_ranges, snapshot.total_ranges
        ),
        None => downloaded,
    };
    if snapshot.status == "paused" {
        return size;
    }
    let mut line = format!("{size} · {}", format_speed(snapshot.speed_bytes_per_sec));
    // 剩余时间用 Core 给的 eta_seconds，和工作台显示一致。
    if let Some(left) = snapshot
        .eta_seconds
        .filter(|_| snapshot.speed_bytes_per_sec > 0)
    {
        if left >= 60 {
            line.push_str(&format!(" · 剩余 {} 分 {} 秒", left / 60, left % 60));
        } else {
            line.push_str(&format!(" · 剩余 {left} 秒"));
        }
    }
    line
}

/// Whether the HUD bar can show a real percentage (bytes known, or VOD segment count known).
pub(crate) fn progress_is_known(snapshot: &TaskSnapshot) -> bool {
    !is_processing_status(&snapshot.status)
        && (snapshot.total_bytes.is_some_and(|total| total > 0)
            || (!snapshot.is_live
                && matches!(
                    snapshot.resource_kind,
                    ResourceKind::Hls | ResourceKind::Dash
                )
                && snapshot.total_ranges > 0))
}

pub(crate) fn progress_window_logical_size(expanded: bool) -> (f32, f32) {
    (
        PROGRESS_HUD_WIDTH,
        if expanded {
            PROGRESS_HUD_EXPANDED_HEIGHT
        } else {
            PROGRESS_HUD_COMPACT_HEIGHT
        },
    )
}

pub(crate) fn resize_progress_window(item: &ProgressWindow, expanded: bool) {
    let (width, height) = progress_window_logical_size(expanded);
    let height = height + if item.get_failed() { 36.0 } else { 0.0 };
    item.set_expanded(expanded);
    native_window::set_window_logical_size(item.window(), width, height);
    round_native_window(item.window());
    native_window::fit_to_work_area(item.window());
    item.window().request_redraw();
    let weak = item.as_weak();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(item) = weak.upgrade() else {
            return;
        };
        let (width, height) = progress_window_logical_size(item.get_expanded());
        let height = height + if item.get_failed() { 36.0 } else { 0.0 };
        native_window::set_window_logical_size(item.window(), width, height);
        round_native_window(item.window());
        native_window::fit_to_work_area(item.window());
        item.window().request_redraw();
    });
}

pub(crate) fn clear_progress_hud_task_state(
    rendered_hud_task: &Mutex<Option<String>>,
    hud_action_gen: &std::sync::atomic::AtomicU64,
) {
    if let Ok(mut rendered) = rendered_hud_task.lock() {
        if rendered.take().is_some() {
            hud_action_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_hud_task_action_result(
    item: &ProgressWindow,
    active_hud: &Mutex<ActiveTaskHud>,
    rendered_hud_task: &Mutex<Option<String>>,
    hud_action_gen: &std::sync::atomic::AtomicU64,
    action_gen: u64,
    result_task_id: &str,
    sent_action: &str,
    result: Result<(), String>,
) {
    if result.is_err() && sent_action == "pause" {
        if let Ok(mut hud) = active_hud.lock() {
            hud.clear_pause_pin(result_task_id);
        }
    }
    if rendered_hud_task
        .lock()
        .ok()
        .and_then(|task| task.clone())
        .as_deref()
        != Some(result_task_id)
        || hud_action_gen.load(std::sync::atomic::Ordering::Acquire) != action_gen
    {
        return;
    }
    item.set_action_busy(false);
    item.set_action_error(result.is_err());
    item.set_action_text(match result {
        Ok(()) if matches!(sent_action, "pause" | "resume" | "retry") => "".into(),
        Ok(()) => "指令已发送".into(),
        Err(error) => format!("操作失败：{error}").into(),
    });
}

pub(crate) fn snapshot_folder(snapshot: &TaskSnapshot, fallback_dir: &str) -> Option<String> {
    let dir = snapshot.download_dir.trim();
    if !dir.is_empty() {
        return Some(dir.to_owned());
    }
    let output = snapshot.output_path.trim();
    if !output.is_empty() {
        if let Some(parent) = std::path::Path::new(output)
            .parent()
            .and_then(|path| path.to_str())
            .filter(|path| !path.trim().is_empty())
        {
            return Some(parent.to_owned());
        }
    }
    let fallback = fallback_dir.trim();
    if !fallback.is_empty() {
        return Some(fallback.to_owned());
    }
    None
}

pub(crate) fn build_progress_speed_data(task: &TaskSnapshot) -> (Vec<f32>, String) {
    let speeds = crate::speed_stats::summarize(task.speed_bytes_per_sec, &task.speed_history);
    let stats_text = if speeds.peak > 0 {
        format!(
            "峰值 {} · 平均 {}",
            format_speed(speeds.peak),
            format_speed(speeds.average)
        )
    } else {
        String::new()
    };
    let mut raw: Vec<u64> = task
        .speed_history
        .iter()
        .rev()
        .take(PROGRESS_SPEED_HISTORY_LIMIT)
        .copied()
        .collect();
    raw.reverse();
    if raw.is_empty() && task.speed_bytes_per_sec > 0 {
        raw.push(task.speed_bytes_per_sec);
    }
    if raw.is_empty() {
        return (Vec::new(), stats_text);
    }
    let maximum = raw.iter().copied().max().unwrap_or(1).max(1) as f32;
    let normalized = raw
        .into_iter()
        .map(|sample| (sample as f32 / maximum).clamp(0.0, 1.0))
        .collect();
    (normalized, stats_text)
}

pub(crate) fn format_hud_connection_summary(task: &TaskSnapshot) -> String {
    if task.connection_parts.is_empty() {
        return if task.active_workers > 0 {
            format!("{} 个活动连接", task.active_workers)
        } else if task.status == "paused" {
            "连接已暂停".into()
        } else {
            "单连接传输".into()
        };
    }
    let done = task
        .connection_parts
        .iter()
        .filter(|part| part.state == "done")
        .count();
    let active_parts = task
        .connection_parts
        .iter()
        .filter(|part| part.state == "active")
        .count() as u32;
    let active = task.active_workers.max(active_parts);
    format!(
        "{active} 个连接 · 已完成 {done}/{} 段",
        task.connection_parts.len()
    )
}

/// Ordered view of the tasks currently shown by the progress HUD. Entries are
/// kept sorted by (activation, task_id): the default selection is the task
/// activated earliest, with simultaneous activations broken by lowest task_id.
/// Users can also cycle between tracked tasks in-place and pin a HUD-paused
/// task so Pause/Resume works directly without hiding the HUD.
#[derive(Default)]
pub(crate) struct ActiveTaskHud {
    pub(crate) entries: Vec<ActiveTaskEntry>,
    pub(crate) next_activation: u64,
    pub(crate) selected_task_id: Option<String>,
    pub(crate) pinned_paused: HashSet<String>,
    pub(crate) recently_live: HashSet<String>,
    pub(crate) processing_started_at: HashMap<String, std::time::Instant>,
}

pub(crate) struct ActiveTaskEntry {
    pub(crate) task_id: String,
    pub(crate) activation: u64,
    pub(crate) snapshot: TaskSnapshot,
}

impl ActiveTaskHud {
    pub(crate) fn sync_selection(&mut self) {
        if self.entries.is_empty() {
            self.selected_task_id = None;
            return;
        }
        let still_present = self
            .selected_task_id
            .as_deref()
            .is_some_and(|selected| self.entries.iter().any(|entry| entry.task_id == selected));
        if !still_present {
            self.selected_task_id = self.entries.first().map(|entry| entry.task_id.clone());
        }
    }

    pub(crate) fn current_snapshot(&self) -> Option<TaskSnapshot> {
        if let Some(selected) = self.selected_task_id.as_deref() {
            if let Some(entry) = self.entries.iter().find(|entry| entry.task_id == selected) {
                return Some(entry.snapshot.clone());
            }
        }
        self.entries.first().map(|entry| entry.snapshot.clone())
    }

    /// Pin a tracked task so pausing it from the HUD keeps it visible in place.
    pub(crate) fn mark_pause_requested(&mut self, task_id: &str) {
        if self.entries.iter().any(|entry| entry.task_id == task_id) {
            self.pinned_paused.insert(task_id.to_owned());
        }
    }

    /// Remove a pause pin (e.g. if the pause command failed).
    pub(crate) fn clear_pause_pin(&mut self, task_id: &str) {
        self.pinned_paused.remove(task_id);
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.task_id == task_id && entry.snapshot.status == "paused")
        {
            self.entries.remove(index);
            self.sync_selection();
        }
    }

    /// Dismiss inactive tasks when the user closes the HUD, keeping live transfers.
    pub(crate) fn dismiss_paused(&mut self) -> Option<TaskSnapshot> {
        self.pinned_paused.clear();
        self.entries
            .retain(|entry| task_is_active(&entry.snapshot.status));
        self.sync_selection();
        self.current_snapshot()
    }

    /// Dismiss only the currently displayed failed task so any other active
    /// download stays visible in the HUD.
    pub(crate) fn dismiss_current_failed(&mut self) -> Option<TaskSnapshot> {
        let target = self.current_snapshot().filter(|s| s.status == "failed")?;
        self.recently_live.remove(&target.task_id);
        self.entries.retain(|entry| entry.task_id != target.task_id);
        self.sync_selection();
        self.current_snapshot()
    }

    pub(crate) fn sync_processing_clock(
        &mut self,
        task_id: &str,
        status: &str,
        now: std::time::Instant,
    ) {
        if is_processing_status(status) {
            self.processing_started_at
                .entry(task_id.to_owned())
                .or_insert(now);
        } else {
            self.processing_started_at.remove(task_id);
        }
    }

    pub(crate) fn processing_elapsed_secs(
        &self,
        task_id: &str,
        now: std::time::Instant,
    ) -> Option<u64> {
        self.processing_started_at
            .get(task_id)
            .map(|started| now.saturating_duration_since(*started).as_secs())
    }

    /// Fold a task snapshot into the view and return the snapshot the HUD
    /// should display afterwards (None when no task is active or pinned anymore).
    #[cfg(test)]
    pub(crate) fn observe(&mut self, snapshot: TaskSnapshot) -> Option<TaskSnapshot> {
        self.observe_at(snapshot, std::time::Instant::now())
    }

    pub(crate) fn observe_at(
        &mut self,
        snapshot: TaskSnapshot,
        now: std::time::Instant,
    ) -> Option<TaskSnapshot> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.task_id == snapshot.task_id);
        let is_live = hls_client::status_is(&snapshot.status, hls_client::TaskStatus::is_live);
        if is_live {
            self.recently_live.insert(snapshot.task_id.clone());
        }
        if task_is_active(&snapshot.status) {
            self.pinned_paused.remove(&snapshot.task_id);
            self.sync_processing_clock(&snapshot.task_id, &snapshot.status, now);
            match index {
                Some(index) => self.entries[index].snapshot = snapshot,
                None => {
                    let activation = self.next_activation;
                    self.next_activation += 1;
                    let entry = ActiveTaskEntry {
                        task_id: snapshot.task_id.clone(),
                        activation,
                        snapshot,
                    };
                    let insert_at = self.entries.partition_point(|existing| {
                        existing.activation < entry.activation
                            || (existing.activation == entry.activation
                                && existing.task_id < entry.task_id)
                    });
                    self.entries.insert(insert_at, entry);
                }
            }
        } else if snapshot.status == "failed" {
            self.pinned_paused.remove(&snapshot.task_id);
            self.processing_started_at.remove(&snapshot.task_id);
            let was_live = self.recently_live.remove(&snapshot.task_id);
            match index {
                Some(index) => self.entries[index].snapshot = snapshot,
                None if was_live => {
                    let activation = self.next_activation;
                    self.next_activation += 1;
                    let entry = ActiveTaskEntry {
                        task_id: snapshot.task_id.clone(),
                        activation,
                        snapshot,
                    };
                    let insert_at = self.entries.partition_point(|existing| {
                        existing.activation < entry.activation
                            || (existing.activation == entry.activation
                                && existing.task_id < entry.task_id)
                    });
                    self.entries.insert(insert_at, entry);
                }
                None => {}
            }
        } else if snapshot.status == "paused" && self.pinned_paused.contains(&snapshot.task_id) {
            self.processing_started_at.remove(&snapshot.task_id);
            if let Some(index) = index {
                self.entries[index].snapshot = snapshot;
            } else {
                self.pinned_paused.remove(&snapshot.task_id);
            }
        } else {
            if !is_live {
                self.recently_live.remove(&snapshot.task_id);
            }
            self.pinned_paused.remove(&snapshot.task_id);
            self.processing_started_at.remove(&snapshot.task_id);
            if let Some(index) = index {
                self.entries.remove(index);
            }
        }
        self.sync_selection();
        self.current_snapshot()
    }

    /// Drop a task deleted while tracked and return the snapshot the HUD should
    /// display afterwards.
    pub(crate) fn remove(&mut self, task_id: &str) -> Option<TaskSnapshot> {
        self.pinned_paused.remove(task_id);
        self.recently_live.remove(task_id);
        self.processing_started_at.remove(task_id);
        self.entries.retain(|entry| entry.task_id != task_id);
        self.sync_selection();
        self.current_snapshot()
    }

    /// Reconcile HUD entries against a fresh full snapshot after reconnect/resync.
    pub(crate) fn reconcile(&mut self, tasks: &[TaskSnapshot]) -> Option<TaskSnapshot> {
        let now = std::time::Instant::now();
        let by_id: HashMap<&str, &TaskSnapshot> = tasks
            .iter()
            .map(|task| (task.task_id.as_str(), task))
            .collect();
        self.entries.retain(|entry| {
            let Some(snapshot) = by_id.get(entry.task_id.as_str()) else {
                return false;
            };
            task_is_active(&snapshot.status)
                || snapshot.status == "failed"
                || (snapshot.status == "paused" && self.pinned_paused.contains(&entry.task_id))
        });
        for entry in &mut self.entries {
            if let Some(snapshot) = by_id.get(entry.task_id.as_str()) {
                entry.snapshot = (*snapshot).clone();
                if task_is_active(&snapshot.status) {
                    self.pinned_paused.remove(&entry.task_id);
                }
            }
        }
        self.pinned_paused
            .retain(|id| self.entries.iter().any(|entry| &entry.task_id == id));
        for snapshot in tasks.iter().filter(|task| task_is_active(&task.status)) {
            if !self
                .entries
                .iter()
                .any(|entry| entry.task_id == snapshot.task_id)
            {
                self.observe_at(snapshot.clone(), now);
            }
        }
        self.processing_started_at.retain(|id, _| {
            self.entries
                .iter()
                .any(|entry| &entry.task_id == id && is_processing_status(&entry.snapshot.status))
        });
        for entry in &self.entries {
            if is_processing_status(&entry.snapshot.status) {
                self.processing_started_at
                    .entry(entry.task_id.clone())
                    .or_insert(now);
            }
        }
        self.sync_selection();
        self.current_snapshot()
    }

    /// Switch the displayed HUD task forward/backward with wrap-around.
    pub(crate) fn cycle(&mut self, delta: i32) -> Option<TaskSnapshot> {
        if self.entries.is_empty() {
            self.selected_task_id = None;
            return None;
        }
        let len = self.entries.len();
        let current = self
            .selected_task_id
            .as_deref()
            .and_then(|selected| {
                self.entries
                    .iter()
                    .position(|entry| entry.task_id == selected)
            })
            .unwrap_or(0);
        let next = (current as isize + delta as isize).rem_euclid(len as isize) as usize;
        self.selected_task_id = Some(self.entries[next].task_id.clone());
        Some(self.entries[next].snapshot.clone())
    }

    /// 1-based `(current, total)` position for the multi-task switcher badge.
    pub(crate) fn task_position(&self) -> (usize, usize) {
        if self.entries.is_empty() {
            return (0, 0);
        }
        let current = self
            .selected_task_id
            .as_deref()
            .and_then(|selected| {
                self.entries
                    .iter()
                    .position(|entry| entry.task_id == selected)
            })
            .unwrap_or(0);
        (current + 1, self.entries.len())
    }

    pub(crate) fn primary_task_id(&self) -> Option<String> {
        self.current_snapshot().map(|snapshot| snapshot.task_id)
    }
}

pub(crate) const COMPLETE_AUTO_DISMISS_DURATION: Duration = Duration::from_secs(10);

/// 悬浮进度条的共享状态：窗口、任务集合、当前渲染的任务和操作代数。
#[derive(Clone)]
pub(crate) struct ProgressHud {
    pub(crate) window: slint::Weak<ProgressWindow>,
    pub(crate) tasks: Arc<Mutex<ActiveTaskHud>>,
    pub(crate) rendered_task: Arc<Mutex<Option<String>>>,
    pub(crate) action_gen: Arc<std::sync::atomic::AtomicU64>,
    /// 用户拖动过窗口后不再自动归位。
    pub(crate) user_moved: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// 选中的任务、它在多任务切换器里的位置、本地处理已用秒数。
pub(crate) struct HudSelection {
    pub(crate) snapshot: TaskSnapshot,
    pub(crate) position: (usize, usize),
    pub(crate) processing_elapsed: Option<u64>,
}

impl ProgressHud {
    pub(crate) fn new(
        window: slint::Weak<ProgressWindow>,
        user_moved: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        Self {
            window,
            tasks: Arc::default(),
            rendered_task: Arc::default(),
            action_gen: Arc::default(),
            user_moved,
        }
    }

    /// 在任务集合上执行 `select`，返回它选出的任务。
    pub(crate) fn select(
        &self,
        select: impl FnOnce(&mut ActiveTaskHud, std::time::Instant) -> Option<TaskSnapshot>,
    ) -> Option<HudSelection> {
        let mut tasks = self.tasks.lock().ok()?;
        let now = std::time::Instant::now();
        let snapshot = select(&mut tasks, now)?;
        Some(HudSelection {
            position: tasks.task_position(),
            processing_elapsed: tasks.processing_elapsed_secs(&snapshot.task_id, now),
            snapshot,
        })
    }

    pub(crate) fn show(
        &self,
        settings: PresenterRuntimeSettings,
        fallback_dir: &str,
        selection: &HudSelection,
    ) {
        reset_progress_action_for_new_task(
            &self.window,
            &self.rendered_task,
            &self.action_gen,
            &selection.snapshot.task_id,
        );
        render_progress_hud(
            &self.window,
            settings,
            &selection.snapshot,
            selection.position,
            fallback_dir,
            selection.processing_elapsed,
            self.user_moved.as_ref(),
        );
    }

    pub(crate) fn hide(&self) {
        clear_progress_hud_task_state(&self.rendered_task, &self.action_gen);
        if let Some(item) = self.window.upgrade() {
            item.set_action_busy(false);
            item.set_action_error(false);
            item.set_action_text("".into());
            let _ = item.hide();
        }
    }

    /// 显示 `select` 选出的任务；没有可显示的任务就收起悬浮条。
    pub(crate) fn show_selected(
        &self,
        settings: PresenterRuntimeSettings,
        fallback_dir: &str,
        select: impl FnOnce(&mut ActiveTaskHud, std::time::Instant) -> Option<TaskSnapshot>,
    ) {
        match self.select(select) {
            Some(selection) => self.show(settings, fallback_dir, &selection),
            None => self.hide(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn update_task_windows(
    snapshot: TaskSnapshot,
    settings: PresenterRuntimeSettings,
    fallback_dir: &str,
    hud: &ProgressHud,
    complete: &slint::Weak<CompleteWindow>,
    completed_task: &RefCell<Option<String>>,
    completed_notified: &RefCell<HashSet<String>>,
    complete_shown_at: Option<&std::cell::Cell<Option<std::time::Instant>>>,
) {
    if task_is_active(&snapshot.status) {
        completed_notified.borrow_mut().remove(&snapshot.task_id);
    }
    hud.show_selected(settings, fallback_dir, |tasks, now| {
        tasks.observe_at(snapshot.clone(), now)
    });
    if crate::presenter::status_eq(&snapshot.status, hls_client::TaskStatus::Completed)
        && completed_notified
            .borrow_mut()
            .insert(snapshot.task_id.clone())
    {
        *completed_task.borrow_mut() = Some(snapshot.task_id.clone());
        if settings.open_folder_on_complete {
            let task_id = snapshot.task_id.clone();
            thread::spawn(move || {
                let _ = CoreIpcClient::connect().and_then(|mut client| {
                    client.command(CoreCommand::OpenCompleted {
                        task_id,
                        folder: true,
                    })
                });
            });
        }
        if let Some(item) = complete.upgrade() {
            item.set_task_id(snapshot.task_id.clone().into());
            item.set_action_busy(false);
            item.set_action_text("".into());
        }
        if settings.sound_enabled {
            completion_sound();
        }
        if settings.show_complete {
            if let Some(item) = complete.upgrade() {
                apply_completed_snapshot_to_toast(&item, &snapshot);
                if let Some(shown_at) = complete_shown_at {
                    shown_at.set(Some(std::time::Instant::now()));
                }
                present_complete_toast(&item, &hud.window);
            }
        }
    }
}

pub(crate) fn reset_progress_action_for_new_task(
    progress: &slint::Weak<ProgressWindow>,
    rendered_hud_task: &Mutex<Option<String>>,
    hud_action_gen: &std::sync::atomic::AtomicU64,
    task_id: &str,
) {
    let Ok(mut rendered) = rendered_hud_task.lock() else {
        return;
    };
    if rendered.as_deref() == Some(task_id) {
        return;
    };
    *rendered = Some(task_id.to_string());
    hud_action_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if let Some(item) = progress.upgrade() {
        item.set_hidden_by_user(false);
        item.set_action_busy(false);
        item.set_action_error(false);
        item.set_action_text("".into());
    }
}

pub(crate) fn render_progress_hud(
    progress: &slint::Weak<ProgressWindow>,
    settings: PresenterRuntimeSettings,
    snapshot: &TaskSnapshot,
    position: (usize, usize),
    fallback_dir: &str,
    processing_elapsed: Option<u64>,
    user_moved: Option<&Arc<std::sync::atomic::AtomicBool>>,
) {
    if !settings.show_progress {
        return;
    }
    let Some(item) = progress.upgrade() else {
        return;
    };
    let paused = snapshot.status == "paused";
    let failed = snapshot.status == "failed";
    if failed && !item.get_failed() {
        item.set_hidden_by_user(false);
    }
    if item.get_hidden_by_user() {
        return;
    }
    trace(&format!(
        "render progress: {} {} {}",
        snapshot.task_id, snapshot.status, snapshot.downloaded_bytes
    ));
    let failure_changed = item.get_failed() != failed;
    item.set_failed(failed);
    if failure_changed {
        resize_progress_window(&item, item.get_expanded());
    }
    let processing = is_processing_status(&snapshot.status);
    let progress_known = progress_is_known(snapshot);
    item.set_headline(format_progress_headline(snapshot, progress_known).into());
    let (head, tail) = split_name_tail(task_display_name(snapshot));
    item.set_filename(head.into());
    item.set_filename_tail(tail.into());
    item.set_paused(paused);
    item.set_processing(processing);
    // The pause/resume request is settled once the snapshot reaches the requested state,
    // even if the RPC reply has not arrived yet.
    let pending = item.get_pending_action();
    if item.get_action_busy()
        && ((paused && pending == "pause")
            || (!paused && pending == "resume")
            || (!failed && pending == "retry"))
    {
        item.set_action_busy(false);
        item.set_pending_action("".into());
        item.set_action_text("".into());
    }
    item.set_status_line(if failed {
        snapshot
            .error_message
            .as_deref()
            .filter(|message| !message.trim().is_empty())
            .unwrap_or("下载未能完成，请重试或查看任务详情")
            .into()
    } else {
        format_progress_status_line(snapshot, processing_elapsed).into()
    });
    item.set_progress(task_progress(snapshot));
    item.set_segments(slint::ModelRc::new(slint::VecModel::from(
        build_segment_blocks(snapshot),
    )));
    item.set_progress_known(progress_known);
    item.set_task_index(position.0.max(1) as i32);
    item.set_task_count(position.1 as i32);
    let (speed_history, speed_stats) = build_progress_speed_data(snapshot);
    item.set_speed_history(slint::ModelRc::new(slint::VecModel::from(speed_history)));
    item.set_speed_stats(speed_stats.into());
    item.set_connection_summary(format_hud_connection_summary(snapshot).into());
    item.set_can_open_folder(snapshot_folder(snapshot, fallback_dir).is_some());
    let first_show = !item.window().is_visible();
    if first_show {
        if settings.workbench_visible {
            trace("suppressing floating progress HUD while main workbench is visible");
            return;
        }
        if native_window::is_foreground_fullscreen_or_busy() {
            trace("suppressing background progress HUD while foreground fullscreen/busy");
            return;
        }
        item.invoke_enter();
    }
    if first_show && native_window::show_non_activating(&item, false, false).is_ok() {
        round_native_window(item.window());
        let moved = user_moved.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
        if !moved {
            native_window::position_bottom_right_hud(item.window(), 16.0, 36.0);
            #[cfg(windows)]
            {
                let weak = item.as_weak();
                let moved_flag = user_moved.cloned();
                let _ = slint::spawn_local(async move {
                    let Some(item) = weak.upgrade() else {
                        return;
                    };
                    use slint::winit_030::WinitWindowAccessor;
                    if item.window().winit_window().await.is_ok()
                        && item.window().is_visible()
                        && !moved_flag
                            .as_ref()
                            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        native_window::position_bottom_right_hud(item.window(), 16.0, 36.0);
                    }
                });
            }
        } else {
            native_window::fit_to_work_area(item.window());
        }
    }
    // show/resize 由 round_native_window 清缓存；普通进度更新保留局部重绘。
    item.window().request_redraw();
}
