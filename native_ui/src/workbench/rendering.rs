//! Rendering.

use super::*;

impl Workbench {
    pub(super) fn render(&self) {
        let state = self.state.borrow();
        self.rows.set_vec(
            state
                .visible
                .iter()
                .filter_map(|id| {
                    state
                        .tasks
                        .get(id)
                        .map(|task| row(task, state.selected.contains(id)))
                })
                .collect::<Vec<_>>(),
        );
        *self.positions.borrow_mut() = state
            .visible
            .iter()
            .enumerate()
            .map(|(index, id)| (id.clone(), index))
            .collect();
        drop(state);
        self.render_sort();
        self.render_status();
        self.render_menu();
        self.render_inspector();
    }

    pub(super) fn render_sort(&self) {
        let sort = self.state.borrow().sort.clone();
        let column = sort.split(':').next().unwrap_or("queue");
        let descending = sort.ends_with(":desc");
        self.window.set_sort_column(column.into());
        self.window.set_sort_descending(descending);
    }

    pub(super) fn sync_speed_limit_pill(&self, enabled: bool, kib: u64) {
        self.window.set_speed_limit_enabled(enabled);
        self.window
            .set_speed_limit_kib(kib.min(i32::MAX as u64) as i32);
        self.window
            .set_speed_limit_label(format_speed_limit_pill(enabled, kib).into());
    }

    /// Table width the columns must fill; computed once in `WorkbenchWindow.table-viewport`.
    pub(super) fn table_viewport(&self) -> f32 {
        self.window.get_table_viewport()
    }

    pub(super) fn render_columns(&self) {
        let columns = crate::table_layout::columns(self.table_viewport());
        self.window.set_columns(ModelRc::new(VecModel::from(
            columns
                .into_iter()
                .map(|c| crate::TaskColumn {
                    id: c.id.into(),
                    label: c.label.into(),
                    width: c.width,
                })
                .collect::<Vec<_>>(),
        )));
    }

    pub(super) fn render_selection(&self) {
        let state = self.state.borrow();
        for index in 0..self.rows.row_count() {
            if let Some(mut row) = self.rows.row_data(index) {
                let selected = state.selected.contains(row.id.as_str());
                if row.selected != selected {
                    row.selected = selected;
                    self.rows.set_row_data(index, row);
                }
            }
        }
        self.window.set_selected_count(state.selected.len() as i32);
        self.window.set_all_selected(
            !state.visible.is_empty() && state.selected.len() == state.visible.len(),
        );
        drop(state);
        self.render_status();
        self.render_menu();
        self.render_inspector();
    }

    pub(super) fn render_inspector(&self) {
        if !self.window.get_inspector_open() {
            return;
        }
        let state = self.state.borrow();
        let focused = state
            .anchor
            .as_ref()
            .filter(|id| state.selected.contains(*id))
            .or_else(|| state.visible.iter().find(|id| state.selected.contains(*id)))
            .and_then(|id| state.tasks.get(id));
        let Some(task) = focused else {
            self.window.set_inspector_title("".into());
            self.window.set_inspector_mirrors("".into());
            self.window.set_inspector_checksum("".into());
            self.window.set_inspector_checksum_tone("".into());
            self.window.set_inspector_av("".into());
            self.window.set_inspector_av_tone("".into());
            self.window.set_inspector_diagnostic("".into());
            self.window.set_inspector_diagnostic_hint("".into());
            self.window.set_inspector_logs("".into());
            self.window.set_inspector_segments(ModelRc::default());
            self.window.set_inspector_speed_history(ModelRc::default());
            self.window.set_inspector_can_open_folder(false);
            return;
        };
        let title = if !task.filename.is_empty() {
            task.filename.as_str()
        } else if !task.title.is_empty() {
            task.title.as_str()
        } else {
            task.task_id.as_str()
        };
        let kind = file_tile_kind(&task.filename, &task.url, task.resource_kind);
        self.window.set_inspector_title(title.into());
        self.window.set_inspector_kind(kind.into());
        self.window
            .set_inspector_status(crate::task_status_label(&task.status).into());
        self.window
            .set_inspector_status_code(task.status.clone().into());
        let active_speed = if crate::task_is_active(&task.status) {
            task.speed_bytes_per_sec
        } else {
            0
        };
        self.window
            .set_inspector_transfer(crate::format_transfer(task, active_speed).into());
        let connection_header = crate::format_connection_summary(task)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        self.window
            .set_inspector_connections(connection_header.into());
        let telemetry = summarize_task_telemetry(task);
        self.window
            .set_inspector_mirrors(telemetry.mirror_summary.into());
        self.window
            .set_inspector_checksum(telemetry.checksum_badge.into());
        self.window
            .set_inspector_checksum_tone(telemetry.checksum_tone.into());
        self.window.set_inspector_av(telemetry.av_badge.into());
        self.window.set_inspector_av_tone(telemetry.av_tone.into());
        self.window.set_inspector_diagnostic(
            task.error_message
                .as_deref()
                .unwrap_or_default()
                .trim()
                .into(),
        );
        self.window
            .set_inspector_diagnostic_hint(task.error_hint.trim().into());
        let speeds = crate::speed_stats::summarize(active_speed, &task.speed_history);
        self.window.set_inspector_speed_stats(
            if speeds.peak > 0 {
                format!(
                    "峰值 {} · 平均 {}",
                    crate::format_speed(speeds.peak),
                    crate::format_speed(speeds.average)
                )
            } else {
                String::new()
            }
            .into(),
        );
        self.window
            .set_inspector_progress(crate::task_progress(task));
        self.window
            .set_inspector_segments(ModelRc::new(VecModel::from(crate::build_segment_blocks(
                task,
            ))));
        let maximum = task.speed_history.iter().copied().max().unwrap_or(1).max(1) as f32;
        self.window
            .set_inspector_speed_history(ModelRc::new(VecModel::from(
                task.speed_history
                    .iter()
                    .rev()
                    .take(60)
                    .copied()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|value| value as f32 / maximum)
                    .collect::<Vec<_>>(),
            )));
        self.window
            .set_inspector_can_open_folder(task_action_allowed(task, "open_folder"));
        let logs = if task.log_tail.is_empty() {
            String::new()
        } else {
            task.log_tail
                .iter()
                .rev()
                .take(24)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.window.set_inspector_logs(logs.into());
    }

    pub(super) fn render_menu(&self) {
        let state = self.state.borrow();
        let selected: Vec<_> = state
            .selected
            .iter()
            .filter_map(|id| state.tasks.get(id))
            .collect();
        let any_media_selected = selected.iter().any(|task| is_media_capable_task(task));
        let any_refreshable = selected
            .iter()
            .any(|task| task_action_allowed(task, "refresh_browser"));
        let entries = [
            ("开始 / 继续", "start", "play", "transfer"),
            ("暂停", "pause", "pause", "transfer"),
            ("结束录制并保存", "task:finish", "stop", "transfer"),
            ("重新下载", "task:retry", "retry", "transfer"),
            ("取消", "cancel", "close", "transfer"),
            ("播放", "task:play", "play-circle", "media"),
            ("投屏", "task:cast", "cast", "media"),
            ("打开文件", "task:open", "file", "file"),
            ("打开所在位置", "task:open_folder", "folder", "file"),
            ("复制文件", "task:copy_file", "copy", "file"),
            ("复制下载链接", "task:copy_url", "link", "file"),
            (
                "刷新下载地址（浏览器辅助）",
                "task:refresh_browser",
                "refresh",
                "file",
            ),
            ("详情与日志", "details", "details", "file"),
            ("移动到队列", "queues", "queue", "queue"),
            ("置顶", "task:queue_top", "to-top", "queue"),
            ("上移", "task:queue_up", "arrow-up", "queue"),
            ("下移", "task:queue_down", "arrow-down", "queue"),
            ("置底", "task:queue_bottom", "to-bottom", "queue"),
            ("删除任务", "delete", "delete", "danger"),
            ("删除任务和文件", "delete_files", "delete", "danger"),
        ];
        let mut prev_group: Option<&str> = None;
        let mut rows = Vec::with_capacity(entries.len());
        for (label, action, icon, group) in &entries {
            if *action == "task:finish"
                && !selected
                    .iter()
                    .any(|task| task_action_allowed(task, "finish"))
            {
                continue;
            }
            if *group == "media" && !any_media_selected {
                continue;
            }
            if *action == "task:refresh_browser" && !any_refreshable {
                continue;
            }
            let enabled = match *action {
                "details" | "queues" => !selected.is_empty(),
                "start" => selected
                    .iter()
                    .any(|task| task_start_action(task).is_some()),
                "pause" => selected.iter().any(|t| task_action_allowed(t, "pause")),
                "cancel" => selected.iter().any(|t| task_action_allowed(t, "cancel")),
                action => selected.iter().any(|t| {
                    task_action_allowed(t, action.strip_prefix("task:").unwrap_or(action))
                }),
            };
            let divider = prev_group.is_some_and(|prev| prev != *group);
            prev_group = Some(*group);
            rows.push(TaskMenuRow {
                label: (*label).into(),
                action: (*action).into(),
                icon: (*icon).into(),
                enabled,
                divider,
            });
        }
        // Progress updates must not recreate a menu item while the pointer is pressed.
        if self.menu.row_count() != rows.len() {
            self.menu.set_vec(rows);
        } else {
            for (index, entry) in rows.into_iter().enumerate() {
                if self.menu.row_data(index).as_ref() != Some(&entry) {
                    self.menu.set_row_data(index, entry);
                }
            }
        }
    }

    pub(super) fn render_status(&self) {
        let state = self.state.borrow();
        let counts = state.nav_counts();
        let nav = |id: &str, label: &str, icon: &str, group: &str, heading: &str| NavigationRow {
            id: id.into(),
            label: label.into(),
            icon: icon.into(),
            group: group.into(),
            heading: heading.into(),
            count: counts.get(id).copied().unwrap_or_default(),
            active: state.filter == id || (id == "all" && state.filter.is_empty()),
        };
        let mut navigation = vec![nav("all", "全部任务", "folder", "status", "任务状态")];
        for (id, label) in [
            ("running", "进行中"),
            ("queued", "排队中"),
            ("paused", "已暂停"),
            ("completed", "已完成"),
            ("failed", "失败 / 取消"),
        ] {
            navigation.push(nav(id, label, id, "status", ""));
        }
        let mut profiles = match self.settings_response.borrow().as_ref() {
            Some(CorePipeResponse::Settings { queue_profiles, .. }) => queue_profiles.clone(),
            _ => vec![hls_client::QueueProfile::default()],
        };
        profiles.sort_by_key(|profile| profile.priority);
        for (index, profile) in profiles.iter().enumerate() {
            navigation.push(nav(
                &format!("queue:{}", profile.id),
                &profile.name,
                "queue",
                "queues",
                if index == 0 { "下载队列" } else { "" },
            ));
        }
        for (index, (id, label, icon)) in [
            ("media", "媒体", "media"),
            ("program", "程序", "program"),
            ("archive", "压缩包", "archive"),
            ("other", "其他", "file"),
        ]
        .iter()
        .enumerate()
        {
            navigation.push(nav(
                &format!("category:{id}"),
                label,
                icon,
                "categories",
                if index == 0 { "分类" } else { "" },
            ));
        }
        self.window.set_heading(
            navigation
                .iter()
                .find(|entry| entry.active)
                .map_or("全部任务".into(), |entry| entry.label.clone()),
        );
        // Keep row identity (focus and UIA nodes) across idle status ticks.
        if self.navigation.row_count() != navigation.len() {
            self.navigation.set_vec(navigation);
        } else {
            for (index, entry) in navigation.into_iter().enumerate() {
                if self.navigation.row_data(index).as_ref() != Some(&entry) {
                    self.navigation.set_row_data(index, entry);
                }
            }
        }
        self.window.set_task_count(state.tasks.len() as i32);
        self.window.set_visible_count(state.visible.len() as i32);
        let can_start =
            |tasks: &[&TaskSnapshot]| tasks.iter().any(|task| task_start_action(task).is_some());
        let can_pause =
            |tasks: &[&TaskSnapshot]| tasks.iter().any(|task| task_action_allowed(task, "pause"));
        let selected = state.selected_tasks();
        self.window.set_can_start(can_start(&selected));
        self.window.set_can_pause(can_pause(&selected));
        self.window.set_can_delete(
            selected
                .iter()
                .any(|task| task_action_allowed(task, "delete")),
        );
        let all = state.all_tasks();
        self.window.set_can_start_all(can_start(&all));
        self.window.set_can_pause_all(can_pause(&all));
        let speed: u64 = state
            .tasks
            .values()
            .filter(|task| crate::task_is_active(&task.status))
            .map(|task| task.speed_bytes_per_sec)
            .sum();
        let (connection_count, connections_idle) =
            connection_pill(state.tasks.values(), self.default_concurrency.get());
        let has_completed = state.tasks.values().any(|task| {
            crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed)
        });
        self.window.set_connection_count(connection_count.into());
        self.window.set_connections_idle(connections_idle);
        self.window.set_can_clear_completed(has_completed);
        self.window
            .set_telemetry_speed(crate::format_speed(speed).into());
        self.window.set_selected_count(state.selected.len() as i32);
        self.window.set_all_selected(
            !state.visible.is_empty() && state.selected.len() == state.visible.len(),
        );
        let online = self.engine_online.get();
        self.window.set_engine_online(online);
        self.window.set_connection(
            if online {
                "下载引擎已连接"
            } else {
                "正在重连下载引擎…"
            }
            .into(),
        );
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TaskTelemetrySummary {
    pub(super) mirror_summary: String,
    pub(super) checksum_badge: String,
    pub(super) checksum_tone: &'static str,
    pub(super) av_badge: String,
    pub(super) av_tone: &'static str,
    pub(super) av_detail: String,
}

pub(super) fn checksum_algorithm_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "SHA-256".into();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "sha256" | "sha-256" => "SHA-256".into(),
        "sha1" | "sha-1" => "SHA-1".into(),
        "md5" => "MD5".into(),
        "sha512" | "sha-512" => "SHA-512".into(),
        _ => trimmed.to_ascii_uppercase(),
    }
}

/// Workbench connection pill "connected/allowed" over tasks that are transferring now.
/// Numerator: each task's `active_workers` (HTTP/FTP segmented transfers report it; HLS/DASH
/// currently report 0). Denominator: each task's cap `max_workers` (its `TaskSpec.concurrency`),
/// falling back to the default concurrency for snapshots that carry no cap.
/// With nothing transferring it reads `0/default` and is shown dimmed (`idle == true`).
pub(super) fn connection_pill<'a>(
    tasks: impl Iterator<Item = &'a TaskSnapshot>,
    default_concurrency: u32,
) -> (String, bool) {
    let default_concurrency = default_concurrency.max(1);
    let (mut connected, mut allowed, mut running) = (0u32, 0u32, false);
    for task in tasks
        .filter(|task| hls_client::status_is(&task.status, hls_client::TaskStatus::is_transferring))
    {
        running = true;
        let cap = if task.max_workers > 0 {
            task.max_workers
        } else {
            default_concurrency
        };
        connected = connected.saturating_add(task.active_workers.min(cap));
        allowed = allowed.saturating_add(cap);
    }
    if running {
        (format!("{connected}/{allowed}"), false)
    } else {
        (format!("0/{default_concurrency}"), true)
    }
}

pub(super) fn summarize_task_telemetry(task: &TaskSnapshot) -> TaskTelemetrySummary {
    let mut summary = TaskTelemetrySummary::default();

    if !task.mirror_status.is_empty() {
        let total = task.mirror_status.len();
        let available = task
            .mirror_status
            .iter()
            .filter(|mirror| matches!(mirror.state.as_str(), "active" | "pending"))
            .count();
        summary.mirror_summary = format!("镜像源 {available}/{total} 可用");
    } else if !task.mirrors.is_empty() {
        summary.mirror_summary = format!("镜像源 {} 个已配置", task.mirrors.len());
    }

    if let Some(verified) = task.checksum_verified {
        let algo = checksum_algorithm_label(&task.checksum_algorithm);
        if verified {
            summary.checksum_badge = format!("{algo} 校验通过");
            summary.checksum_tone = "success";
        } else {
            summary.checksum_badge = format!("{algo} 校验不匹配");
            summary.checksum_tone = "fail";
        }
    }

    if let Some(scan) = task.av_scan.as_ref() {
        let state = scan.state.trim();
        let (badge, tone) = match state {
            "clean" => ("安全扫描：通过".to_owned(), "success"),
            "threat" => ("安全扫描：发现风险".to_owned(), "fail"),
            "error" => ("安全扫描：异常".to_owned(), "warn"),
            "skipped" => ("安全扫描：已跳过".to_owned(), "muted"),
            "" => (String::new(), ""),
            other => (format!("安全扫描：{other}"), "info"),
        };
        summary.av_badge = badge;
        summary.av_tone = tone;
        summary.av_detail = scan.detail.trim().to_owned();
    }

    summary
}

/// Why a row is in its state, shown under the status: the failure reason, a scheduled pause,
/// or a finished file that is no longer on disk. Empty when the status says it all.
pub(super) fn row_note(task: &TaskSnapshot) -> String {
    use hls_client::TaskStatus;
    let status = TaskStatus::parse(&task.status);
    match status {
        Some(TaskStatus::Failed | TaskStatus::Canceled) => {
            let message = task
                .error_message
                .as_deref()
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default();
            match (message, task.http_status) {
                ("", Some(code)) => format!("HTTP {code}"),
                (message, _) => message.to_owned(),
            }
        }
        Some(TaskStatus::Paused) if task.paused_by_schedule => "按计划暂停".into(),
        Some(TaskStatus::Completed) if task.output_missing => "文件已移除".into(),
        _ => String::new(),
    }
}

pub(super) fn row(task: &TaskSnapshot, selected: bool) -> TaskRow {
    let name = if task.filename.is_empty() {
        &task.title
    } else {
        &task.filename
    };
    let kind = file_tile_kind(&task.filename, &task.url, task.resource_kind);
    let scheme = task
        .url
        .split_once(':')
        .map_or("HTTP", |(scheme, _)| scheme)
        .to_ascii_uppercase();
    let protocol_badge: &str = if task.is_live && task.resource_kind == ResourceKind::File {
        "FLV"
    } else if task.is_live {
        "LIVE"
    } else {
        match task.resource_kind {
            ResourceKind::Live => "LIVE",
            kind @ (ResourceKind::Hls
            | ResourceKind::Dash
            | ResourceKind::Ftp
            | ResourceKind::Sftp) => crate::resource_kind_label(kind),
            ResourceKind::File => match scheme.as_str() {
                "FTP" => "FTP",
                "SFTP" => "SFTP",
                _ => "",
            },
        }
    };
    let extension = crate::file_extension(name);
    let host = crate::url_host(&task.url);
    let mut meta_parts = Vec::with_capacity(3);
    if protocol_badge.is_empty() {
        meta_parts.push(if matches!(scheme.as_str(), "HTTP" | "HTTPS") {
            scheme
        } else {
            "HTTP".into()
        });
    }
    if let Some(ext) = extension {
        meta_parts.push(ext.to_ascii_uppercase());
    }
    if !host.is_empty() {
        meta_parts.push(host);
    }
    if meta_parts.is_empty() {
        meta_parts.push("文件下载".into());
    }
    let metadata = meta_parts.join(" · ");
    let actions: &[(&str, &str)] =
        if crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed) {
            &[
                ("play", "播放"),
                ("open", "打开文件"),
                ("open_folder", "打开所在位置"),
                ("retry", "重新下载"),
            ]
        } else {
            &[
                ("finish", "结束录制并保存"),
                ("pause", "暂停"),
                ("resume", "继续"),
                ("retry", "重试"),
                ("start", "开始"),
                ("play", "播放"),
                ("open_folder", "打开所在位置"),
            ]
        };
    let primary = actions
        .iter()
        .copied()
        .find(|(action, _)| task_action_allowed(task, action));
    let (name_head, name_tail) = crate::split_name_tail(name);
    TaskRow {
        id: task.task_id.clone().into(),
        name: name.as_str().into(),
        name_head: name_head.into(),
        name_tail: name_tail.into(),
        status: crate::task_status_label(&task.status).into(),
        size: task
            .total_bytes
            .map(crate::format_bytes)
            .unwrap_or_else(|| "未知".into())
            .into(),
        speed: if crate::task_is_active(&task.status) && task.speed_bytes_per_sec > 0 {
            crate::format_speed(task.speed_bytes_per_sec)
        } else {
            "—".into()
        }
        .into(),
        eta: if crate::task_is_active(&task.status) {
            task.eta_seconds
                .map(crate::format_clock)
                .unwrap_or_default()
        } else {
            String::new()
        }
        .into(),
        note: row_note(task).into(),
        progress: crate::task_progress(task),
        selected,
        kind: kind.into(),
        protocol: protocol_badge.into(),
        metadata: metadata.into(),
        status_code: task.status.clone().into(),
        primary_action: primary.map_or("", |(action, _)| action).into(),
        primary_label: primary.map_or("", |(_, label)| label).into(),
    }
}
