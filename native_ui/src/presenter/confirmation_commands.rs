//! Confirmation commands.

use crate::*;

pub(crate) fn bind_confirm_commands(
    confirm: &ConfirmWindow,
    offer_state: &EventLoopState,
    workbench: &Rc<RefCell<Option<Rc<workbench::Workbench>>>>,
) {
    let pending = &offer_state.pending;
    let active_handoff = &offer_state.active_handoff;
    let presenter_settings = &offer_state.presenter_settings;
    let known_tasks = &offer_state.known_tasks;
    confirm.on_notice({
        let workbench = Rc::clone(workbench);
        move |message| {
            if let Some(window) = workbench.borrow().as_ref() {
                window.show_notice("warning", message);
            }
        }
    });
    confirm.on_command({
        let pending = Arc::clone(pending);
        let active_handoff = Arc::clone(active_handoff);
        let presenter_settings = Arc::clone(presenter_settings);
        let known_tasks = Arc::clone(known_tasks);
        let offer_state = offer_state.clone();
        let workbench = Rc::clone(workbench);
        let window = confirm.as_weak();
        move |command| {
            let command = command.to_string();
            trace(&format!("confirm command: {command}"));
            match command.as_str() {
                "accept"
                | "accept_paused"
                | "rename_copy"
                | "accept_long_path"
                | "accept_paused_long_path"
                | "copy_long_path" => {
                    let copy = matches!(command.as_str(), "rename_copy" | "copy_long_path");
                    let start_paused = matches!(
                        command.as_str(),
                        "accept_paused" | "accept_paused_long_path"
                    );
                    let allow_long = matches!(
                        command.as_str(),
                        "accept_long_path" | "accept_paused_long_path" | "copy_long_path"
                    );
                    let Some(offer) = pending.lock().ok().and_then(|items| items.front().cloned())
                    else {
                        return;
                    };
                    let Some(item) = window.upgrade() else {
                        return;
                    };
                    if item.get_busy() {
                        return;
                    }
                    let filename = item.get_filename().to_string();
                    let download_dir = item.get_download_dir().trim().to_string();
                    let category = item.get_category().to_string();
                    let remember = item.get_remember_directory() && !download_dir.is_empty();
                    let queue_id = presenter_settings
                        .lock()
                        .map(|settings| settings.queue_id_at(item.get_queue_index()))
                        .unwrap_or_else(|_| hls_client::DEFAULT_QUEUE_ID.to_string());
                    let taken: Vec<String> = if copy {
                        known_tasks
                            .lock()
                            .map(|tasks| {
                                tasks
                                    .tasks()
                                    .iter()
                                    .map(|task| task.filename.clone())
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    item.set_rejecting(false);
                    item.set_busy_action(
                        if start_paused {
                            "accept_paused"
                        } else {
                            "accept"
                        }
                        .into(),
                    );
                    item.set_busy(true);
                    if copy {
                        item.set_duplicate_text("".into());
                        item.set_duplicate_task_id("".into());
                    }
                    clear_confirm_issue(&item);
                    let pending = Arc::clone(&pending);
                    let active_handoff = Arc::clone(&active_handoff);
                    let presenter_settings = Arc::clone(&presenter_settings);
                    let known_tasks = Arc::clone(&known_tasks);
                    let weak = item.as_weak();
                    thread::spawn(move || {
                        let map_issue = |issue: target_check::TargetIssue| {
                            let (text, mut actions) = issue.presentation_for(copy);
                            if start_paused {
                                for (_, cmd) in &mut actions {
                                    if *cmd == "accept_long_path" {
                                        *cmd = "accept_paused_long_path";
                                    }
                                }
                            }
                            (text, actions)
                        };
                        let retry_command = if copy {
                            "rename_copy"
                        } else if start_paused {
                            "accept_paused"
                        } else {
                            "accept"
                        };
                        let mut renamed_filename: Option<String> = None;
                        let result = (|| {
                            let filename = confirmed_filename(&filename).map_err(map_issue)?;
                            let filename = if copy {
                                let unique =
                                    target_check::unique_name(&download_dir, filename, &taken)
                                        .map_err(|error| {
                                            (error, [("选择其他位置", "browse"), ("", "")])
                                        })?;
                                renamed_filename = Some(unique.clone());
                                unique
                            } else {
                                filename.to_owned()
                            };
                            target_check::check_target(&download_dir, &filename, allow_long)
                                .map_err(map_issue)?;
                            (|| {
                                let mut client = CoreIpcClient::connect()?;
                                let events = client.command(CoreCommand::AcceptHandoff {
                                    handoff_id: offer.handoff_id.clone(),
                                    filename,
                                    download_dir: download_dir.clone(),
                                    allow_duplicate: copy,
                                    trusted_ui: true,
                                    start_paused,
                                    queue_id,
                                    spec_override: None,
                                })?;
                                for envelope in &events {
                                    update_known_tasks(
                                        &known_tasks,
                                        envelope.sequence,
                                        &envelope.event,
                                    );
                                }
                                core_feedback::command_result(events)?;
                                if !download_dir.is_empty() {
                                    if let Ok(mut settings) = presenter_settings.lock() {
                                        settings.record_recent_dir(&download_dir);
                                    }
                                }
                                if remember {
                                    if let Err(error) = remember_category_directory(
                                        &mut client,
                                        &presenter_settings,
                                        &category,
                                        download_dir,
                                    ) {
                                        let _ = weak.upgrade_in_event_loop(move |item| {
                                            item.invoke_open_workbench(true, "".into());
                                            item.invoke_notice(
                                                format!("下载已提交，但保存分类目录失败：{error}")
                                                    .into(),
                                            );
                                        });
                                    }
                                }
                                Ok::<(), String>(())
                            })()
                            .map_err(|error| {
                                (
                                    format!("未能开始下载：{error}"),
                                    [("重试", retry_command), ("选择其他位置", "browse")],
                                )
                            })
                        })();
                        // Core 的终态事件按 ID 移除队列项。处理较晚的失败时不能改到下一个确认窗。
                        if let Err((text, actions)) = result {
                            let _ = weak.upgrade_in_event_loop(move |item| {
                                let current = active_handoff.lock().ok().is_some_and(|id| {
                                    id.as_deref() == Some(offer.handoff_id.as_str())
                                });
                                if current
                                    && pending.lock().ok().is_some_and(|items| {
                                        items.front().is_some_and(|entry| {
                                            entry.handoff_id == offer.handoff_id
                                        })
                                    })
                                {
                                    if let Some(renamed) = renamed_filename {
                                        item.set_filename(renamed.into());
                                        sync_confirm_save_preview(&item);
                                        item.set_duplicate_text("".into());
                                        item.set_duplicate_task_id("".into());
                                    }
                                    item.set_busy(false);
                                    item.set_busy_action("".into());
                                    set_confirm_issue(&item, &text, actions);
                                }
                            });
                        }
                    });
                }
                "reject" => {
                    let Some(item) = window.upgrade() else { return };
                    if item.get_busy() {
                        return;
                    }
                    let Some(offer) = pending.lock().ok().and_then(|items| items.front().cloned())
                    else {
                        return;
                    };
                    let suppress_site_kind = item.get_suppress_site_kind();
                    item.set_rejecting(true);
                    item.set_busy_action("reject".into());
                    item.set_busy(true);
                    clear_confirm_issue(&item);
                    let weak = item.as_weak();
                    let active_handoff = Arc::clone(&active_handoff);
                    thread::spawn(move || {
                        let handoff_id = offer.handoff_id;
                        let result = CoreIpcClient::connect().and_then(|mut client| {
                            client
                                .command(CoreCommand::RejectHandoff {
                                    handoff_id: handoff_id.clone(),
                                    suppress_site_kind,
                                })
                                .and_then(core_feedback::command_result)
                        });
                        if let Err(error) = result {
                            let _ =
                                weak.upgrade_in_event_loop(move |item| {
                                    if active_handoff.lock().ok().is_some_and(|id| {
                                        id.as_deref() == Some(handoff_id.as_str())
                                    }) {
                                        item.set_busy(false);
                                        item.set_busy_action("".into());
                                        set_confirm_issue(
                                            &item,
                                            &format!("取消未送达主程序：{error}"),
                                            [("重试取消", "reject"), ("", "")],
                                        );
                                    }
                                });
                        }
                    });
                }
                "browse" => {
                    let Some(item) = window.upgrade() else {
                        return;
                    };
                    let Some(handoff_id) = active_handoff.lock().ok().and_then(|id| id.clone())
                    else {
                        return;
                    };
                    let picked = file_dialogs::folder(
                        native_window::hwnd(item.window()),
                        item.get_download_dir().as_str(),
                    );
                    // The modal picker pumps events, including resolution of the displayed offer.
                    if !active_handoff
                        .lock()
                        .ok()
                        .is_some_and(|id| id.as_ref() == Some(&handoff_id))
                    {
                        return;
                    }
                    match picked {
                        Ok(Some(path)) => {
                            offer_state
                                .confirm_dir_overridden
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            item.set_download_dir(path.clone().into());
                            sync_confirm_save_preview(&item);
                            if let Ok(mut settings) = presenter_settings.lock() {
                                settings.record_recent_dir(&path);
                                sync_confirm_selectors(&item, &settings, &path, None);
                            }
                            clear_confirm_issue(&item);
                            refresh_confirm_duplicate(&item, &offer_state);
                            offer_state.disk_space_probe.request(
                                &item,
                                current_pending_size(&pending),
                                false,
                            );
                        }
                        Ok(None) => {}
                        Err(error) => set_confirm_issue(&item, &error, [("", ""), ("", "")]),
                    }
                    return;
                }
                "recent_dir" => {
                    if let Some(item) = window.upgrade() {
                        offer_state
                            .confirm_dir_overridden
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        sync_confirm_save_preview(&item);
                        clear_confirm_issue(&item);
                        refresh_confirm_duplicate(&item, &offer_state);
                        offer_state.disk_space_probe.request(
                            &item,
                            current_pending_size(&pending),
                            false,
                        );
                    }
                    return;
                }
                "dir_edited" => {
                    if let Some(item) = window.upgrade() {
                        offer_state
                            .confirm_dir_overridden
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        sync_confirm_save_preview(&item);
                        clear_confirm_issue(&item);
                        refresh_confirm_duplicate(&item, &offer_state);
                        offer_state.disk_space_probe.request(
                            &item,
                            current_pending_size(&pending),
                            false,
                        );
                    }
                    return;
                }
                "toggle_details" => {
                    if let Some(item) = window.upgrade() {
                        item.set_details_expanded(!item.get_details_expanded());
                        fit_confirm_window(&item);
                    }
                    return;
                }
                "filename_edited" => {
                    if let Some(item) = window.upgrade() {
                        let current_offer =
                            pending.lock().ok().and_then(|items| items.front().cloned());
                        let resource_kind = current_offer
                            .as_ref()
                            .map_or(ResourceKind::File, |offer| offer.resource_kind);
                        let expected_size = current_offer.as_ref().map_or(0, |offer| offer.size);
                        if let Ok(settings) = presenter_settings.lock() {
                            sync_confirm_filename_category(
                                &item,
                                &settings,
                                resource_kind,
                                offer_state
                                    .confirm_dir_overridden
                                    .load(std::sync::atomic::Ordering::Relaxed),
                            );
                        }
                        sync_confirm_save_preview(&item);
                        if let Some(offer) = current_offer.as_ref() {
                            item.set_resource_meta(
                                format_resource_meta(offer, &item.get_filename()).into(),
                            );
                        }
                        refresh_confirm_duplicate(&item, &offer_state);
                        offer_state
                            .disk_space_probe
                            .request(&item, expected_size, false);
                    }
                    return;
                }
                "recheck_duplicate" => {
                    if let Some(item) = window.upgrade() {
                        refresh_confirm_duplicate(&item, &offer_state);
                        offer_state.disk_space_probe.request(
                            &item,
                            current_pending_size(&pending),
                            false,
                        );
                    }
                    return;
                }
                "default_dir" | "fix_name" | "shorten" => {
                    let Some(item) = window.upgrade() else {
                        return;
                    };
                    let filename = item.get_filename().to_string();
                    let directory = item.get_download_dir().to_string();
                    match command.as_str() {
                        "default_dir" => {
                            offer_state
                                .confirm_dir_overridden
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            let default_dir = hls_client::default_v7_download_dir()
                                .to_string_lossy()
                                .into_owned();
                            item.set_download_dir(default_dir.clone().into());
                            if let Ok(settings) = presenter_settings.lock() {
                                sync_confirm_selectors(&item, &settings, &default_dir, None);
                            }
                        }
                        "fix_name" => item.set_filename(target_check::fix_name(&filename).into()),
                        "shorten" => {
                            let Some(short) = target_check::shorten_to_fit(&directory, &filename)
                            else {
                                set_confirm_issue(
                                    &item,
                                    "目录太长，无法保留文件类型。请选择较短的保存位置。",
                                    [("选择其他位置", "browse"), ("", "")],
                                );
                                return;
                            };
                            item.set_filename(short.into());
                        }
                        _ => unreachable!(),
                    }
                    if matches!(command.as_str(), "fix_name" | "shorten") {
                        let resource_kind = pending
                            .lock()
                            .ok()
                            .and_then(|items| items.front().map(|offer| offer.resource_kind))
                            .unwrap_or(ResourceKind::File);
                        if let Ok(settings) = presenter_settings.lock() {
                            sync_confirm_filename_category(
                                &item,
                                &settings,
                                resource_kind,
                                offer_state
                                    .confirm_dir_overridden
                                    .load(std::sync::atomic::Ordering::Relaxed),
                            );
                        }
                    }
                    sync_confirm_save_preview(&item);
                    clear_confirm_issue(&item);
                    refresh_confirm_duplicate(&item, &offer_state);
                    offer_state.disk_space_probe.request(
                        &item,
                        current_pending_size(&pending),
                        false,
                    );
                    return;
                }
                "open_existing" => {
                    if let Some(item) = window.upgrade() {
                        item.invoke_open_workbench(true, "".into());
                        let dup_id = item.get_duplicate_task_id().to_string();
                        if !dup_id.is_empty() {
                            let current = workbench.borrow().clone();
                            if let Some(wb) = current.as_ref() {
                                wb.window
                                    .invoke_action(format!("focus_task:{dup_id}").into());
                            }
                        }
                    }
                    return;
                }
                "more" => {
                    let Some(item) = window.upgrade() else {
                        return;
                    };
                    if item.get_busy() {
                        return;
                    }
                    let Some(taken) = take_offer_for_workbench_editor(
                        &item,
                        &pending,
                        &active_handoff,
                        &presenter_settings,
                    ) else {
                        return;
                    };
                    match taken {
                        Some((offer, filename, download_dir, queue_id)) => {
                            item.invoke_open_workbench(true, "".into());
                            let current = workbench.borrow().clone();
                            let opened_in_workbench = if let Some(wb) = current.as_ref() {
                                wb.open_editor_from_offer(
                                    &offer,
                                    &filename,
                                    &download_dir,
                                    &queue_id,
                                );
                                true
                            } else {
                                false
                            };
                            if !offer.handoff_id.is_empty() {
                                let handoff_id = offer.handoff_id;
                                let presenter = if opened_in_workbench {
                                    format!("workbench:{}", presenter_id())
                                } else {
                                    presenter_id().into()
                                };
                                let _ = offer_state.offer_worker.send(
                                    OfferPresentJob::TransferToWorkbench {
                                        handoff_id,
                                        ok: opened_in_workbench,
                                        presenter_id: presenter,
                                    },
                                );
                            }
                            show_next_offer(&window, &offer_state);
                        }
                        None => {
                            item.invoke_open_workbench(true, "".into());
                        }
                    }
                    return;
                }
                _ if command.starts_with("category:") => {
                    let category = command.trim_start_matches("category:");
                    if let (Some(item), Ok(settings)) =
                        (window.upgrade(), presenter_settings.lock())
                    {
                        offer_state
                            .confirm_dir_overridden
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        item.set_category(category.into());
                        let dir = settings.directory_for(category);
                        item.set_download_dir(dir.clone().into());
                        sync_confirm_save_preview(&item);
                        sync_confirm_selectors(&item, &settings, &dir, None);
                        refresh_confirm_duplicate(&item, &offer_state);
                        offer_state.disk_space_probe.request(
                            &item,
                            current_pending_size(&pending),
                            false,
                        );
                    }
                    return;
                }
                _ => return,
            }
            show_next_offer(&window, &offer_state);
        }
    });
    confirm.window().on_close_requested({
        let weak = confirm.as_weak();
        move || {
            if let Some(item) = weak.upgrade() {
                if !item.get_busy() {
                    item.invoke_command("reject".into());
                }
            }
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
}
