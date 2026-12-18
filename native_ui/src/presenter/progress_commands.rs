//! 悬浮进度条的按钮命令。

use crate::*;

pub(crate) fn bind_progress_commands(
    progress: &ProgressWindow,
    confirm: &ConfirmWindow,
    hud: &ProgressHud,
    presenter_settings: &Arc<Mutex<PresenterSettings>>,
    runtime_settings: &Rc<RefCell<PresenterRuntimeSettings>>,
    workbench: &Rc<RefCell<Option<Rc<workbench::Workbench>>>>,
) {
    progress.window().on_close_requested({
        let window = progress.as_weak();
        move || {
            if let Some(item) = window.upgrade() {
                item.invoke_command("hide_progress".into());
            }
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
    progress.on_command({
        let hud = hud.clone();
        let presenter_settings = Arc::clone(presenter_settings);
        let runtime_settings = Rc::clone(runtime_settings);
        let workbench = Rc::clone(workbench);
        let confirm = confirm.as_weak();
        move |command| {
            let action = command.to_string();
            trace(&format!("progress command: {action}"));
            let hud_settings = || {
                let current_workbench = workbench.borrow().clone();
                runtime_settings_for_workbench(
                    *runtime_settings.borrow(),
                    current_workbench.as_ref(),
                )
            };
            match action.as_str() {
                "hide_progress" => {
                    let remaining = hud
                        .tasks
                        .lock()
                        .ok()
                        .and_then(|mut tasks| tasks.dismiss_paused());
                    if remaining.is_none() {
                        clear_progress_hud_task_state(&hud.rendered_task, &hud.action_gen);
                    }
                    if let Some(item) = hud.window.upgrade() {
                        item.set_hidden_by_user(true);
                        let _ = item.hide();
                    }
                }
                "dismiss_failed" => match hud.select(|tasks, _| tasks.dismiss_current_failed()) {
                    Some(next) => hud.show(
                        hud_settings(),
                        &fallback_download_dir(&presenter_settings),
                        &next,
                    ),
                    None => {
                        if let Some(item) = hud.window.upgrade() {
                            item.set_failed(false);
                        }
                        hud.hide();
                    }
                },
                "toggle_expand" => {
                    if let Some(item) = hud.window.upgrade() {
                        let next = !item.get_expanded();
                        resize_progress_window(&item, next);
                    }
                }
                "prev_task" | "next_task" => {
                    let delta = if action == "prev_task" { -1 } else { 1 };
                    if let Some(selected) = hud.select(|tasks, _| tasks.cycle(delta)) {
                        hud.show(
                            hud_settings(),
                            &fallback_download_dir(&presenter_settings),
                            &selected,
                        );
                    }
                }
                "open_workbench" => {
                    let task_id = hud
                        .tasks
                        .lock()
                        .ok()
                        .and_then(|tasks| tasks.primary_task_id());
                    if let Some(confirm_win) = confirm.upgrade() {
                        confirm_win.invoke_open_workbench(true, "".into());
                    }
                    if let Some(task_id) = task_id {
                        let current = workbench.borrow().clone();
                        if let Some(wb) = current.as_ref() {
                            wb.window
                                .invoke_action(format!("focus_task:{task_id}").into());
                        }
                    }
                }
                "open_folder" => {
                    let fallback_dir = fallback_download_dir(&presenter_settings);
                    let target_dir = hud
                        .tasks
                        .lock()
                        .ok()
                        .and_then(|tasks| tasks.current_snapshot())
                        .and_then(|snapshot| snapshot_folder(&snapshot, &fallback_dir))
                        .or_else(|| (!fallback_dir.trim().is_empty()).then_some(fallback_dir));
                    if let Some(item) = hud.window.upgrade() {
                        match target_dir {
                            Some(dir) => match file_dialogs::open(&dir) {
                                Ok(()) => {
                                    item.set_action_error(false);
                                    item.set_action_text("".into());
                                }
                                Err(error) => {
                                    item.set_action_error(true);
                                    item.set_action_text(format!("无法打开目录：{error}").into());
                                }
                            },
                            None => {
                                item.set_action_error(true);
                                item.set_action_text("当前任务未设置保存目录".into());
                            }
                        }
                    }
                }
                "pause" | "resume" | "retry" | "cancel" => {
                    let task_id = hud
                        .tasks
                        .lock()
                        .ok()
                        .and_then(|tasks| tasks.primary_task_id());
                    let Some(task_id) = task_id else {
                        if let Some(item) = hud.window.upgrade() {
                            item.set_action_error(true);
                            item.set_action_text("当前没有可操作的下载任务".into());
                        }
                        return;
                    };
                    let action_gen = hud
                        .action_gen
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                        + 1;
                    if action == "pause" {
                        if let Ok(mut tasks) = hud.tasks.lock() {
                            tasks.mark_pause_requested(&task_id);
                        }
                    }
                    if let Some(item) = hud.window.upgrade() {
                        item.set_action_busy(true);
                        item.set_action_error(false);
                        item.set_pending_action(action.as_str().into());
                        item.set_action_text(
                            match action.as_str() {
                                "pause" => "正在暂停…",
                                "resume" => "正在继续…",
                                "retry" => "正在重试…",
                                _ => "正在取消…",
                            }
                            .into(),
                        );
                    }
                    let hud = hud.clone();
                    thread::spawn(move || {
                        let result = CoreIpcClient::connect().and_then(|mut client| {
                            client
                                .command(CoreCommand::TaskAction {
                                    task_id: task_id.clone(),
                                    action: action.clone(),
                                })
                                .and_then(core_feedback::command_result)
                        });
                        let window = hud.window.clone();
                        let _ = window.upgrade_in_event_loop(move |item| {
                            apply_hud_task_action_result(
                                &item,
                                &hud.tasks,
                                &hud.rendered_task,
                                &hud.action_gen,
                                action_gen,
                                &task_id,
                                &action,
                                result,
                            );
                        });
                    });
                }
                _ => {}
            }
        }
    });
}
