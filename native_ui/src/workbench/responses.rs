//! Responses.

use super::*;

impl Workbench {
    pub(super) fn response(self: &Rc<Self>, response: CorePipeResponse) {
        if let Some(id) = response.request_id() {
            self.outstanding.borrow_mut().remove(&id);
        }
        if let Some(media) = self.media.borrow().as_ref() {
            media.response(&response);
        }
        if let Some(system) = self.system.borrow().as_ref() {
            system.response(&response);
        }
        if let Some(service) = self.service_settings.borrow().as_ref() {
            service.response(&response);
        }
        if let Some(cast) = self.cast.borrow().as_ref() {
            cast.response(&response);
        }
        if let Some(tools) = self.tools.borrow().as_ref() {
            tools.response(&response);
        }
        match response {
            CorePipeResponse::Events { request_id, events } => {
                let has_connection_error = events.iter().any(|envelope| {
                    matches!(
                        &envelope.event,
                        CoreEvent::Error { code, .. } if code == "ui_connection"
                    )
                });
                self.set_engine_online(!has_connection_error);
                for event in &events {
                    self.apply(event);
                }
                let accepted_handoff = events.iter().any(|event| {
                    matches!(
                        event.event,
                        CoreEvent::TaskCreated { .. }
                            | CoreEvent::TaskUpdated { .. }
                            | CoreEvent::HandoffResolved { .. }
                    )
                }) && !events.iter().any(|event| {
                    matches!(
                        event.event,
                        CoreEvent::Error { .. } | CoreEvent::DuplicateOffered { .. }
                    )
                });
                if let Some(submitting) = self
                    .editor_submitting_handoffs
                    .borrow_mut()
                    .remove(&request_id)
                {
                    if !accepted_handoff && submitting.abandoned {
                        self.send(CoreCommand::RejectHandoff {
                            handoff_id: submitting.handoff_id,
                            suppress_site_kind: false,
                        });
                    }
                }
                if request_id == self.editor_id.get() {
                    if let Some(editor) = self.editor.borrow().as_ref() {
                        editor.set_busy(false);
                        for event in &events {
                            match &event.event {
                                CoreEvent::ProbeResult {
                                    resource_kind,
                                    label,
                                    variants,
                                    ..
                                } => {
                                    editor.set_result_tone("info".into());
                                    editor.set_result(label.clone().into());
                                    editor.set_kind(kind_label(*resource_kind).into());
                                    *self.editor_variants.borrow_mut() = variants.clone();
                                    editor.set_variant_index(0);
                                    editor.set_variants(ModelRc::new(VecModel::from(
                                        variants
                                            .iter()
                                            .map(|variant| {
                                                format!(
                                                    "{} · {}p · {} bit/s",
                                                    variant.label,
                                                    variant.height,
                                                    variant.bandwidth
                                                )
                                                .into()
                                            })
                                            .collect::<Vec<_>>(),
                                    )));
                                }
                                CoreEvent::TaskCreated { .. } | CoreEvent::TaskUpdated { .. } => {
                                    editor.set_result_tone("success".into());
                                    editor.set_result("任务已交给下载引擎".into())
                                }
                                CoreEvent::DuplicateOffered { message, .. } => {
                                    editor.set_result_tone("warning".into());
                                    editor.set_result(
                                        format!(
                                            "{message}；可勾选“允许重复下载”或修改文件名后重试"
                                        )
                                        .into(),
                                    );
                                    if editor.window().is_visible() {
                                        editor.set_advanced_expanded(true);
                                    }
                                }
                                CoreEvent::Error { message, .. } => {
                                    editor.set_result_tone("error".into());
                                    editor.set_result(message.clone().into());
                                    if editor.window().is_visible() {
                                        editor.set_advanced_expanded(true);
                                    }
                                }
                                _ => {}
                            }
                        }
                        if accepted_handoff {
                            self.editor_handoff.borrow_mut().take();
                            editor.set_cookie("".into());
                            editor.set_headers("".into());
                            if editor.get_mode().as_str() == "curl" {
                                editor.set_url("".into());
                            }
                            let _ = editor.hide();
                        }
                    }
                }
                if let Some(path) = self.exports.borrow_mut().remove(&request_id) {
                    if let Some(data) = events.iter().find_map(|event| {
                        if let CoreEvent::TaskExport { data, .. } = &event.event {
                            Some(data)
                        } else {
                            None
                        }
                    }) {
                        match file_dialogs::write_export(&path, data) {
                            Ok(()) => {
                                self.show_notice("success", format!("已导出：{}", path.display()))
                            }
                            Err(error) => self.show_notice("error", format!("导出失败：{error}")),
                        }
                    }
                }
                let log_refresh = self.details_log_request.get() == Some(request_id);
                if log_refresh {
                    self.details_log_request.set(None);
                }
                for event in events {
                    if let CoreEvent::TaskLog { task_id, lines } = event.event {
                        if let Some((id, window)) = self.details.borrow().as_ref() {
                            if *id == task_id {
                                self.details_full_log.set(true);
                                window.set_logs(lines.join("\n").into());
                                if log_refresh {
                                    window.set_footer_tone("success".into());
                                    window.set_footer_status("任务日志已刷新".into());
                                }
                            }
                        }
                    }
                }
            }
            response @ CorePipeResponse::Settings { request_id, .. } => {
                self.set_engine_online(true);
                if let CorePipeResponse::Settings {
                    task_sort,
                    reduce_motion,
                    speed_limit_enabled,
                    speed_limit_kib,
                    default_concurrency,
                    ..
                } = &response
                {
                    let concurrency = (*default_concurrency).clamp(1, u32::MAX as u64) as u32;
                    if self.default_concurrency.replace(concurrency) != concurrency {
                        self.render_status();
                    }
                    let speed_toggle_settled = {
                        let mut pending_toggle = self.speed_limit_toggle.borrow_mut();
                        match &mut *pending_toggle {
                            Some((_, latest_id, _, _)) if *latest_id == request_id => {
                                *pending_toggle = None;
                                true
                            }
                            Some((first_id, latest_id, base_enabled, base_kib))
                                if request_id >= *first_id && request_id < *latest_id =>
                            {
                                *base_enabled = *speed_limit_enabled;
                                *base_kib = *speed_limit_kib;
                                false
                            }
                            Some(_) => false,
                            None => true,
                        }
                    };
                    self.apply_appearance(
                        crate::theme::ThemeMode::from_response(Some(&response)).is_dark(),
                        *reduce_motion || hls_client::os_reduce_motion(),
                    );
                    if speed_toggle_settled {
                        self.sync_speed_limit_pill(*speed_limit_enabled, *speed_limit_kib);
                    }
                    let changed = self.state.borrow().sort != *task_sort;
                    if changed {
                        self.state.borrow_mut().sort = task_sort.clone();
                        self.state.borrow_mut().rebuild();
                        self.render();
                    }
                }
                let completed_queue_save = {
                    let mut pending = self.queue_save.borrow_mut();
                    if pending
                        .as_ref()
                        .is_some_and(|save| save.request_id == request_id)
                    {
                        pending.take()
                    } else {
                        None
                    }
                };
                if let Some(save) = completed_queue_save {
                    if let Some(editor) = self.queues.borrow_mut().as_mut() {
                        if let CorePipeResponse::Settings { queue_profiles, .. } = &response {
                            editor.receive_saved_profiles(queue_profiles.clone());
                        }
                        editor.window.set_busy(false);
                        editor.window.set_status_tone("success".into());
                        editor.window.set_status("队列已保存".into());
                    }
                    if let Some((task_ids, queue_id)) = save.assignment {
                        self.send(CoreCommand::AssignQueue { task_ids, queue_id });
                    }
                }
                let settings_saved = self.settings_save_id.get() == Some(request_id);
                if settings_saved {
                    self.settings_save_id.set(None);
                    if let Some(editor) = self.settings.borrow_mut().as_mut() {
                        editor.receive_settings(&response, true);
                        editor.window.set_busy(false);
                        editor.window.set_status_tone("success".into());
                        editor.window.set_status("设置已保存".into());
                    }
                } else if let Some(editor) = self.settings.borrow_mut().as_mut() {
                    editor.receive_settings(&response, false);
                    sync_settings_edit_status(editor);
                }
                *self.settings_response.borrow_mut() = Some(response.clone());
                if let Some(editor) = self.editor.borrow().as_ref() {
                    self.sync_editor_queues(editor, None);
                    if editor.get_download_dir().trim().is_empty() {
                        if let CorePipeResponse::Settings { download_dir, .. } = &response {
                            if !download_dir.trim().is_empty() {
                                editor.set_download_dir(download_dir.clone().into());
                            }
                        }
                    }
                }
                self.render_status();
                if self.settings_open_id.get() == Some(request_id) {
                    self.settings_open_id.set(None);
                    self.open_settings(&response);
                }
                if self.queues_open_id.get() == Some(request_id) {
                    self.queues_open_id.set(None);
                    self.open_queues();
                }
            }
            CorePipeResponse::Snapshot {
                tasks,
                latest_sequence,
                browser_connected,
                ..
            } => {
                self.set_engine_online(true);
                self.set_browser_connected(browser_connected);
                self.merge_snapshot(tasks, latest_sequence);
            }
            CorePipeResponse::Error {
                request_id,
                code,
                message,
            } => {
                if code == "ui_connection" {
                    self.set_engine_online(false);
                }
                if let Some((_, _, rollback_enabled, rollback_kib)) = {
                    let mut pending_toggle = self.speed_limit_toggle.borrow_mut();
                    if pending_toggle
                        .as_ref()
                        .is_some_and(|(_, latest_id, _, _)| Some(*latest_id) == request_id)
                    {
                        pending_toggle.take()
                    } else {
                        None
                    }
                } {
                    self.sync_speed_limit_pill(rollback_enabled, rollback_kib);
                }
                self.show_notice("error", message.clone());
                if let Some(req_id) = request_id {
                    if self.details_log_request.get() == Some(req_id) {
                        self.details_log_request.set(None);
                    }
                    self.exports.borrow_mut().remove(&req_id);
                    if let Some(submitting) =
                        self.editor_submitting_handoffs.borrow_mut().remove(&req_id)
                    {
                        if submitting.abandoned {
                            self.send(CoreCommand::RejectHandoff {
                                handoff_id: submitting.handoff_id,
                                suppress_site_kind: false,
                            });
                        }
                    }
                }
                if request_id == Some(self.editor_id.get()) {
                    if let Some(editor) = self.editor.borrow().as_ref() {
                        editor.set_busy(false);
                        editor.set_result_tone("error".into());
                        editor.set_result(message.clone().into());
                        if editor.window().is_visible() {
                            editor.set_advanced_expanded(true);
                        }
                    }
                }
                if request_id.is_some() && request_id == self.settings_open_id.get() {
                    self.settings_open_id.set(None);
                }
                if request_id.is_some() && request_id == self.queues_open_id.get() {
                    self.queues_open_id.set(None);
                }
                if request_id.is_some() && request_id == self.settings_save_id.get() {
                    self.settings_save_id.set(None);
                    if let Some(settings) = self.settings.borrow().as_ref() {
                        settings.window.set_busy(false);
                        settings.window.set_status_tone("error".into());
                        settings.window.set_status(message.clone().into());
                    }
                }
                if self
                    .queue_save
                    .borrow()
                    .as_ref()
                    .is_some_and(|save| Some(save.request_id) == request_id)
                {
                    self.queue_save.borrow_mut().take();
                    if let Some(editor) = self.queues.borrow().as_ref() {
                        editor.window.set_busy(false);
                        editor.window.set_status_tone("error".into());
                        editor.window.set_status(self.window.get_notice());
                    }
                }
                if let Some((_, window)) = self.details.borrow().as_ref() {
                    if window.window().is_visible() {
                        window.set_footer_tone("error".into());
                        window.set_footer_status(message.into());
                    }
                }
            }
            _ => {}
        }
    }
}
