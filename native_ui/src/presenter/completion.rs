//! Completion.

use crate::*;

pub(crate) fn bind_complete_commands(
    complete: &CompleteWindow,
    confirm: &ConfirmWindow,
    completed_task: &Rc<RefCell<Option<String>>>,
    complete_shown_at: &Rc<std::cell::Cell<Option<std::time::Instant>>>,
    workbench: &Rc<RefCell<Option<Rc<workbench::Workbench>>>>,
    runtime_settings: &Rc<RefCell<PresenterRuntimeSettings>>,
    complete_results_tx: &mpsc::Sender<CompleteCommandResult>,
) {
    complete.on_command({
        let completed_task = Rc::clone(completed_task);
        let complete_shown_at = Rc::clone(complete_shown_at);
        let workbench = Rc::clone(workbench);
        let runtime_settings = Rc::clone(runtime_settings);
        let complete_results_tx = complete_results_tx.clone();
        let confirm = confirm.as_weak();
        let window = complete.as_weak();
        move |command| {
            let Some(item) = window.upgrade() else { return };
            if command == "hide_complete" {
                complete_shown_at.set(None);
                let _ = item.hide();
                return;
            }
            if command == "power_expired" {
                if let Some(wb) = workbench.borrow().as_ref() {
                    wb.window.set_power_action_pending(false);
                }
                clear_complete_power_state(
                    &item,
                    &complete_shown_at,
                    runtime_settings.borrow().show_complete,
                );
                return;
            }
            if item.get_action_busy() {
                return;
            }
            let cancel_power = command == "cancel_power";
            let confirm_power = command == "confirm_power";
            let task_id = completed_task.borrow().clone();
            let request = if cancel_power {
                CoreCommand::CancelPowerAction
            } else if confirm_power {
                CoreCommand::ConfirmPowerAction
            } else if command == "open_file" || command == "open_folder" {
                let Some(task_id) = task_id.clone() else {
                    item.set_action_text("无法找到已完成任务，请在主窗口打开任务详情".into());
                    return;
                };
                CoreCommand::OpenCompleted {
                    task_id,
                    folder: command == "open_folder",
                }
            } else {
                return;
            };
            item.set_action_busy(true);
            item.set_action_text("".into());
            let results_tx = complete_results_tx.clone();
            let confirm_weak = confirm.clone();
            thread::spawn(move || {
                let result = CoreIpcClient::connect()
                    .and_then(|mut client| client.command(request))
                    .and_then(core_feedback::command_result);
                if results_tx
                    .send(CompleteCommandResult {
                        cancel_power,
                        confirm_power,
                        task_id,
                        result,
                    })
                    .is_ok()
                {
                    let _ = confirm_weak.upgrade_in_event_loop(|ui| ui.invoke_core_events_ready());
                }
            });
        }
    });
}

pub(crate) struct CompleteCommandResult {
    pub(crate) cancel_power: bool,
    pub(crate) confirm_power: bool,
    pub(crate) task_id: Option<String>,
    pub(crate) result: Result<(), String>,
}

pub(crate) fn has_active_power_countdown(item: &CompleteWindow) -> bool {
    item.get_power_seconds() > 0 || !item.get_power_hint().is_empty()
}

pub(crate) fn clear_complete_power_state(
    item: &CompleteWindow,
    complete_shown_at: &std::cell::Cell<Option<std::time::Instant>>,
    show_complete: bool,
) {
    item.set_power_hint("".into());
    item.set_power_action_label("".into());
    item.set_power_seconds(0);
    if item.get_task_id().is_empty() || !show_complete {
        complete_shown_at.set(None);
        let _ = item.hide();
    } else {
        complete_shown_at.set(Some(std::time::Instant::now()));
    }
}

pub(crate) fn apply_complete_command_result(
    item: &CompleteWindow,
    workbench: Option<&workbench::Workbench>,
    complete_shown_at: &std::cell::Cell<Option<std::time::Instant>>,
    show_complete: bool,
    completed: CompleteCommandResult,
) {
    // 下一项下载完成后，旧窗口的打开文件结果不能隐藏新通知；
    // 但取消/立即执行电源动作是全局指令，不绑定特定任务 ID。
    let power_action = completed.cancel_power || completed.confirm_power;
    if !power_action && item.get_task_id().as_str() != completed.task_id.as_deref().unwrap_or("") {
        return;
    }
    item.set_action_busy(false);
    match completed.result {
        Ok(()) if completed.cancel_power => {
            if let Some(wb) = workbench {
                wb.window.set_power_action_pending(false);
            }
            clear_complete_power_state(item, complete_shown_at, show_complete);
        }
        Ok(()) if completed.confirm_power => {
            if let Some(wb) = workbench {
                wb.window.set_power_action_pending(false);
            }
            item.set_power_hint("".into());
            item.set_power_action_label("".into());
            item.set_power_seconds(0);
            complete_shown_at.set(None);
            let _ = item.hide();
        }
        // 打开文件或目录不会取消后台电源动作，保留倒计时和取消入口。
        Ok(()) if has_active_power_countdown(item) => {}
        Ok(()) => {
            complete_shown_at.set(None);
            let _ = item.hide();
        }
        Err(error) => item.set_action_text(format!("操作失败：{error}").into()),
    }
}

pub(crate) fn should_hold_complete_toast(
    action_busy: bool,
    power_seconds: i32,
    power_hint: &str,
    cursor_inside: bool,
) -> bool {
    action_busy || power_seconds > 0 || !power_hint.is_empty() || cursor_inside
}

pub(crate) fn present_complete_toast(item: &CompleteWindow, hud: &slint::Weak<ProgressWindow>) {
    if !has_active_power_countdown(item) && native_window::is_foreground_fullscreen_or_busy() {
        trace("suppressing complete toast while foreground fullscreen/busy");
        return;
    }
    let reopening = !item.window().is_visible();
    if reopening {
        item.set_entered(false);
        native_window::set_cloaked(item.window(), true);
    }
    if item.show().is_ok() {
        if reopening {
            play_complete_entrance(item);
        }
        round_native_window(item.window());
        // 进度/失败浮窗还开着时叠在它上方，不盖住失败原因和重试按钮。
        native_window::prepare_bottom_right_toast(item, 16.0, Some(hud.clone()));
    } else {
        native_window::set_cloaked(item.window(), false);
    }
}

pub(crate) fn apply_completed_snapshot_to_toast(item: &CompleteWindow, snapshot: &TaskSnapshot) {
    // 大小 + 保存位置：文件存到了哪里一眼可见，「打开目录」按钮也就有了上下文。
    let size = format_bytes(snapshot.downloaded_bytes);
    item.set_details(
        match snapshot_folder(snapshot, "") {
            Some(folder) => format!("{size} · {folder}"),
            None => size,
        }
        .into(),
    );
    let (head, tail) = split_name_tail(&snapshot.filename);
    item.set_filename(head.into());
    item.set_filename_tail(tail.into());
    item.set_kind(
        crate::workbench::file_tile_kind(&snapshot.filename, &snapshot.url, snapshot.resource_kind)
            .into(),
    );
    if item.get_power_seconds() <= 0 {
        item.set_power_hint("".into());
        item.set_power_action_label("".into());
        item.set_power_seconds(0);
    }
}
