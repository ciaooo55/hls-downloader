//! Actions.

use super::*;

impl Workbench {
    pub(super) fn action(self: &Rc<Self>, action: &str) {
        match action {
            "paste" => self.paste(),
            "toggle_speed_limit" => {
                let current_enabled = self.window.get_speed_limit_enabled();
                let current_kib = self.window.get_speed_limit_kib().max(0) as u64;
                let (next_enabled, effective_kib, values) =
                    crate::presenter::toggle_hud_speed_limit(current_enabled, current_kib);
                let request_id = self.id();
                if self.request(CorePipeRequest::StoreSettings { request_id, values }) {
                    let (first_id, base_enabled, base_kib) = self
                        .speed_limit_toggle
                        .borrow()
                        .map(|(first, _, enabled, kib)| (first, enabled, kib))
                        .unwrap_or((request_id, current_enabled, current_kib));
                    *self.speed_limit_toggle.borrow_mut() =
                        Some((first_id, request_id, base_enabled, base_kib));
                    self.sync_speed_limit_pill(next_enabled, effective_kib);
                }
            }
            "task:copy_url" => {
                let urls: Vec<String> = {
                    let state = self.state.borrow();
                    state
                        .visible
                        .iter()
                        .filter(|id| state.selected.contains(*id))
                        .filter_map(|id| state.tasks.get(id))
                        .map(|task| task.url.trim())
                        .filter(|url| !url.is_empty())
                        .map(str::to_owned)
                        .collect()
                };
                if urls.is_empty() {
                    self.show_notice("warning", "所选任务没有可复制的下载链接");
                    return;
                }
                let joined = urls.join("\n");
                match file_dialogs::write_clipboard_text(&joined) {
                    Ok(()) => self.show_notice(
                        "success",
                        if urls.len() == 1 {
                            "已复制下载链接".into()
                        } else {
                            format!("已复制 {} 条下载链接", urls.len())
                        },
                    ),
                    Err(error) => self.show_notice("error", error),
                }
            }
            "task:refresh_browser" => {
                let target = {
                    let state = self.state.borrow();
                    selected_task_for(&state, "refresh_browser")
                        .map(|task| (task.task_id.clone(), task.source_page_url.trim().to_owned()))
                };
                let Some((task_id, source_page_url)) = target else {
                    self.show_notice("warning", "请选择失败或已暂停的 HTTP/HLS/DASH 任务");
                    return;
                };
                self.send(CoreCommand::ArmTaskRefresh {
                    task_id: task_id.clone(),
                });
                if !source_page_url.is_empty() && file_dialogs::is_safe_web_url(&source_page_url) {
                    match file_dialogs::open(&source_page_url) {
                        Ok(()) => self.show_notice(
                            "info",
                            "已在浏览器打开来源页面，请重新点击下载链接以自动刷新地址并续传",
                        ),
                        Err(error) => {
                            self.show_notice(
                                "warning",
                                format!(
                                    "已开启刷新监听，但未能打开来源页面（{error}），可在详情中手动更新地址"
                                ),
                            );
                            self.open_task_details(task_id);
                        }
                    }
                } else {
                    self.open_task_details(task_id);
                    self.show_notice(
                        "info",
                        "已开启浏览器刷新监听；未记录来源页面，可在详情中手动更新下载地址",
                    );
                }
            }
            "task:copy_file" => {
                let paths = {
                    let state = self.state.borrow();
                    selected_output_paths(
                        state
                            .visible
                            .iter()
                            .filter(|id| state.selected.contains(*id))
                            .filter_map(|id| state.tasks.get(id)),
                    )
                };
                let result = paths.and_then(|paths| {
                    hls_client::file_transfer::write_files(&paths).map(|()| {
                        (
                            "success",
                            format!("已复制 {} 个文件，可粘贴到目标文件夹", paths.len()),
                        )
                    })
                });
                match result {
                    Ok((tone, text)) => self.show_notice(tone, text),
                    Err(error) => self.show_notice("warning", error),
                }
            }
            "sort:queue" => {
                self.state.borrow_mut().sort = "queue:asc".into();
                self.state.borrow_mut().rebuild();
                self.render();
                self.send(CoreCommand::SetSetting {
                    key: "task_sort".into(),
                    value: "queue:asc".into(),
                });
            }
            // task:* 来自任务行（只对选中任务）；tool:* 来自工具菜单（没选中媒体任务时也打开窗口）。
            "task:cast" | "tool:cast" | "task:push_tvbox" | "tool:tvbox" => {
                let tvbox = matches!(action, "task:push_tvbox" | "tool:tvbox");
                let task = selected_task_for(
                    &self.state.borrow(),
                    if tvbox { "push_tvbox" } else { "cast" },
                )
                .map(|task| {
                    (
                        task.task_id.clone(),
                        crate::task_display_name(task).to_owned(),
                    )
                });
                if task.is_none() && action.starts_with("task:") {
                    return;
                }
                if let Some(cast) = self.cast.borrow().as_ref() {
                    cast.show(
                        if tvbox { "tvbox" } else { "cast" },
                        task.as_ref()
                            .map(|(id, title)| (id.as_str(), title.as_str())),
                    );
                }
            }
            "delete" | "delete_files" => {
                let files = action == "delete_files";
                let action = if files { "delete_files" } else { "delete" };
                let ids: Vec<_> = {
                    let state = self.state.borrow();
                    state
                        .visible
                        .iter()
                        .filter(|id| {
                            state.selected.contains(*id)
                                && task_action_allowed(&state.tasks[*id], action)
                        })
                        .cloned()
                        .collect()
                };
                if ids.is_empty() {
                    self.show_notice("warning", "请选择可删除的任务");
                    return;
                }
                let message = format!(
                    "将处理 {} 个任务。\n{}",
                    ids.len(),
                    if files {
                        "任务记录、已下载文件和过程文件都会删除。"
                    } else {
                        "只移除任务和过程文件，已完成文件会保留。"
                    }
                );
                if let Some(system) = self.system.borrow().as_ref() {
                    let weak = Rc::downgrade(self);
                    let command_action = action.to_owned();
                    let label = if files {
                        "删除任务和文件"
                    } else {
                        "删除任务"
                    };
                    system.confirm(
                        if files { "delete_files" } else { "delete" },
                        label,
                        message,
                        label,
                        true,
                        Box::new(move || {
                            if let Some(this) = weak.upgrade() {
                                this.job(WorkbenchJob::Batch(
                                    this.id(),
                                    ids.into_iter()
                                        .map(|task_id| CoreCommand::TaskAction {
                                            task_id,
                                            action: command_action.clone(),
                                        })
                                        .collect(),
                                ));
                            }
                        }),
                    );
                }
            }
            action if action.starts_with("task:") => {
                let action = &action[5..];
                let mut ids: Vec<_> = {
                    let state = self.state.borrow();
                    state
                        .visible
                        .iter()
                        .filter(|id| {
                            state.selected.contains(*id)
                                && task_action_allowed(&state.tasks[*id], action)
                        })
                        .cloned()
                        .collect()
                };
                if matches!(action, "queue_top" | "queue_down") {
                    ids.reverse();
                }
                let commands = ids
                    .into_iter()
                    .map(|task_id| match action {
                        "play" => CoreCommand::PlayTask { task_id },
                        _ => CoreCommand::TaskAction {
                            task_id,
                            action: action.into(),
                        },
                    })
                    .collect::<Vec<_>>();
                if !commands.is_empty() {
                    self.job(WorkbenchJob::Batch(self.id(), commands));
                }
            }
            "theme" | "theme:light" | "theme:dark" => {
                let mode = action
                    .strip_prefix("theme:")
                    .map(crate::theme::ThemeMode::from_values)
                    .unwrap_or_else(|| {
                        crate::theme::ThemeMode::from_response(
                            self.settings_response.borrow().as_ref(),
                        )
                        .next()
                    });
                self.send(CoreCommand::SetSetting {
                    key: "theme_mode".into(),
                    value: mode.code().into(),
                });
            }
            // start/pause/cancel 只作用于选中任务（批量条、右键、空格）；*_all 来自「⋯」菜单，作用于全部任务。
            "start" | "pause" | "cancel" | "start_all" | "pause_all" => {
                let state = self.state.borrow();
                let (targets, action) = match action.strip_suffix("_all") {
                    Some(action) => (state.all_tasks(), action),
                    None => (state.selected_tasks(), action),
                };
                let mut commands = Vec::new();
                for task in targets {
                    let actions = &task.available_actions;
                    let target = match action {
                        "pause" => "pause",
                        "cancel" => "cancel",
                        _ => match task_start_action(task) {
                            Some(action) => action,
                            None => continue,
                        },
                    };
                    if actions.iter().any(|action| action == target) {
                        commands.push(CoreCommand::TaskAction {
                            task_id: task.task_id.clone(),
                            action: target.into(),
                        });
                    }
                }
                drop(state);
                if !commands.is_empty() {
                    self.job(WorkbenchJob::Batch(self.id(), commands));
                }
            }
            "clear_completed" => {
                let ids: HashSet<_> = self.state.borrow().visible_completed().cloned().collect();
                if ids.is_empty() {
                    return;
                }
                if let Some(system) = self.system.borrow().as_ref() {
                    let weak = Rc::downgrade(self);
                    system.confirm(
                        "clear_completed",
                        "清除已完成记录？",
                        format!("将从当前列表移除 {} 条已完成记录，保留已下载的文件。\n筛选之外的任务不受影响。", ids.len()),
                        "清除记录",
                        true,
                        Box::new(move || {
                            if let Some(this) = weak.upgrade() {
                                // The filter or task status may change while confirmation is open.
                                let commands: Vec<_> = this.state.borrow().visible_completed()
                                    .filter(|id| ids.contains(*id))
                                    .map(|id| CoreCommand::TaskAction {
                                        task_id: id.clone(),
                                        action: "delete".into(),
                                    }).collect();
                                if !commands.is_empty() {
                                    this.job(WorkbenchJob::Batch(this.id(), commands));
                                }
                            }
                        }),
                    );
                }
            }
            "new" => self.open_editor("new"),
            "new:batch" => self.open_editor("batch"),
            "new:curl" => self.open_editor("curl"),
            "queues" => self.open_queues(),
            "resource_tools" => self.open_resource_tools("harvest"),
            "resource:crawl" => self.open_resource_tools("crawl"),
            "resource:zip" => self.open_resource_tools("zip"),
            "details" => self.open_details(),
            "system:browser" | "system:notices" | "system:updates" | "system:about" => {
                if let Some(system) = self.system.borrow().as_ref() {
                    system.show(&action["system:".len()..]);
                }
            }
            "power:cancel" => {
                self.window.set_power_action_pending(false);
                self.send(CoreCommand::CancelPowerAction);
            }
            "reset_filter" => {
                let mut state = self.state.borrow_mut();
                state.filter = "all".into();
                state.query.clear();
                state.rebuild();
                drop(state);
                self.window.set_query("".into());
                if self.window.get_notice_show_all() {
                    self.clear_notice();
                }
                self.render();
            }
            action if action.starts_with("focus_task:") => {
                let target_id = &action[11..];
                let needs_reset = {
                    let state = self.state.borrow();
                    if !state.tasks.contains_key(target_id) {
                        self.show_notice("warning", "找不到该任务，请刷新列表");
                        return;
                    }
                    !state.is_visible(target_id)
                };
                if needs_reset {
                    self.action("reset_filter");
                }
                self.state.borrow_mut().select(target_id, false, false);
                self.render_selection();
                let _ = self.show();
                self.open_details();
            }
            "settings" => {
                let request_id = self.id();
                if self.request(CorePipeRequest::LoadSettings { request_id }) {
                    self.settings_open_id.set(Some(request_id));
                } else {
                    self.settings_open_id.set(None);
                }
            }
            "refresh" => {
                self.job(WorkbenchJob::Snapshot(self.id()));
            }
            "import" => {
                match file_dialogs::files(
                    native_window::hwnd(self.window.window()),
                    file_dialogs::FileDialog::ImportTasks,
                ) {
                    Ok(paths) if !paths.is_empty() => self.send(CoreCommand::ImportPaths { paths }),
                    Err(error) => self.show_notice("error", error),
                    _ => {}
                }
            }
            "export" => {
                let task_ids = {
                    let state = self.state.borrow();
                    if state.tasks.is_empty() {
                        self.show_notice("info", "没有可导出的任务");
                        return;
                    }
                    state.selected.iter().cloned().collect()
                };
                match file_dialogs::files(
                    native_window::hwnd(self.window.window()),
                    file_dialogs::FileDialog::ExportTasks,
                ) {
                    Ok(paths) if !paths.is_empty() => {
                        let id = self.id();
                        let path = PathBuf::from(&paths[0]);
                        let format = path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .unwrap_or_default()
                            .to_owned();
                        if self.request(CorePipeRequest::Command {
                            request_id: id,
                            command: CoreCommand::ExportTasks { task_ids, format },
                        }) {
                            self.exports.borrow_mut().insert(id, path);
                        }
                    }
                    Err(error) => self.show_notice("error", error),
                    _ => {}
                }
            }
            // Every Slint action id is wired above (`wiring_tests.rs` checks the list).
            other => hls_client::record_runtime_log(
                "ui_unknown_action",
                serde_json::json!({ "window": "workbench", "action": other }),
            ),
        }
    }

    pub(super) fn paste(self: &Rc<Self>) {
        use hls_client::file_transfer::{read_clipboard, ClipboardContent};
        match read_clipboard() {
            Ok(ClipboardContent::Files(paths)) if !paths.is_empty() => {
                self.send(CoreCommand::ImportPaths { paths })
            }
            Ok(ClipboardContent::Text(text)) if !text.trim().is_empty() => {
                let action = if matches!(text.split_whitespace().next(), Some("curl" | "curl.exe"))
                {
                    "curl"
                } else if text.lines().filter(|line| !line.trim().is_empty()).count() > 1 {
                    "batch"
                } else {
                    "new"
                };
                self.open_editor_with_prefill(action, false);
                if let Some(editor) = self.editor.borrow().as_ref() {
                    editor.set_url(text.trim().into());
                    update_batch_preview(editor);
                }
            }
            Ok(_) => self.show_notice("info", "剪贴板中没有链接或可导入的文件"),
            Err(error) => self.show_notice("error", error),
        }
    }
}
