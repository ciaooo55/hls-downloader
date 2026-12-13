//! Details.

use super::*;

impl Workbench {
    pub(super) fn open_details(self: &Rc<Self>) {
        let Some(id) =
            selected_task_for(&self.state.borrow(), "details").map(|task| task.task_id.clone())
        else {
            self.show_notice("warning", "请选择任务");
            return;
        };
        self.open_task_details(id);
    }

    pub(super) fn open_task_details(self: &Rc<Self>, id: String) {
        if let Some((_, previous)) = self.details.borrow().as_ref() {
            let _ = previous.hide();
        }
        let Ok(window) = DetailsWindow::new() else {
            return;
        };
        native_window::inherit_appearance(&window, &self.window);
        let weak = Rc::downgrade(self);
        window.on_action(move |action| {
            if let Some(this) = weak.upgrade() {
                let details = this.details.borrow();
                let Some((id, window)) = details.as_ref() else {
                    return;
                };
                match action.as_str() {
                    "close" => {
                        let _ = window.hide();
                        window.set_cookie("".into());
                    }
                    "retry" if window.get_can_retry() => {
                        this.send(CoreCommand::TaskAction {
                            task_id: id.clone(),
                            action: "retry".into(),
                        });
                    }
                    "refresh_url" => {
                        let url: String = window.get_url().into();
                        let cookie: String = window.get_cookie().into();
                        window.set_cookie("".into());
                        window.set_footer_tone("info".into());
                        window.set_footer_status("已提交新请求信息并尝试续传".into());
                        this.send(CoreCommand::RefreshTaskRequest {
                            task_id: id.clone(),
                            url,
                            cookie,
                            auto_resume: true,
                        });
                    }
                    "speed" => {
                        let limit = window.get_speed_limit();
                        window.set_footer_tone("info".into());
                        window.set_footer_status("正在更新任务限速…".into());
                        if !this.request(CorePipeRequest::Command {
                            request_id: this.id(),
                            command: CoreCommand::TaskAction {
                                task_id: id.clone(),
                                action: format!("speed:{limit}"),
                            },
                        }) {
                            window.set_footer_tone("error".into());
                            window.set_footer_status(this.window.get_notice());
                        }
                    }
                    "logs" => {
                        window.set_footer_tone("info".into());
                        window.set_footer_status("正在刷新任务日志…".into());
                        let request_id = this.id();
                        this.details_log_request.set(Some(request_id));
                        this.request(CorePipeRequest::Command {
                            request_id,
                            command: CoreCommand::GetTaskLog {
                                task_id: id.clone(),
                            },
                        });
                    }
                    "folder" => this.send(CoreCommand::OpenCompleted {
                        task_id: id.clone(),
                        folder: true,
                    }),
                    "profile" => {
                        window.set_footer_tone("info".into());
                        window.set_footer_status("正在保存站点下载规则…".into());
                        this.send(CoreCommand::SaveSiteProfile {
                            task_id: id.clone(),
                        });
                    }
                    "open_source_page" => {
                        let source_url = window.get_source_page_url().trim().to_owned();
                        if !source_url.is_empty() {
                            if let Err(error) = file_dialogs::open(&source_url) {
                                window.set_footer_tone("error".into());
                                window.set_footer_status(error.clone().into());
                                this.show_notice("error", error);
                            }
                        }
                    }
                    "copy_source_page" => {
                        let source_url = window.get_source_page_url().trim().to_owned();
                        if !source_url.is_empty() {
                            match file_dialogs::write_clipboard_text(&source_url) {
                                Ok(()) => {
                                    window.set_footer_tone("success".into());
                                    window.set_footer_status("已复制来源页面链接".into());
                                    this.show_notice("success", "已复制来源页面链接");
                                }
                                Err(error) => {
                                    window.set_footer_tone("error".into());
                                    window.set_footer_status(error.clone().into());
                                    this.show_notice("error", error);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        let details_weak = window.as_weak();
        window.window().on_close_requested(move || {
            if let Some(window) = details_weak.upgrade() {
                window.set_cookie("".into());
            }
            slint::CloseRequestResponse::HideWindow
        });
        self.details_full_log.set(false);
        *self.details.borrow_mut() = Some((id.clone(), window));
        if let Some((_, window)) = self.details.borrow().as_ref() {
            if let Some(task) = self.state.borrow().tasks.get(&id) {
                window.set_url(task.url.clone().into());
                window.set_speed_limit(task.speed_limit_kib.min(i32::MAX as u32) as i32);
            }
            let _ = window.show();
            native_window::prepare_dialog(
                window,
                true,
                true,
                native_window::hwnd(self.window.window()),
            );
        }
        self.render_details();
        self.send(CoreCommand::GetTaskLog { task_id: id });
    }

    pub(super) fn render_details(&self) {
        let details = self.details.borrow();
        let Some((id, window)) = details.as_ref() else {
            return;
        };
        if !window.window().is_visible() {
            return;
        }
        let state = self.state.borrow();
        let Some(task) = state.tasks.get(id) else {
            let _ = window.hide();
            return;
        };
        let active_speed = if crate::task_is_active(&task.status) {
            task.speed_bytes_per_sec
        } else {
            0
        };
        window.set_filename(crate::task_display_name(task).into());
        window
            .set_kind(super::file_tile_kind(&task.filename, &task.url, task.resource_kind).into());
        window.set_status_code(task.status.clone().into());
        window.set_progress_known(
            crate::progress_is_known(task)
                || crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed),
        );
        window.set_can_retry(
            (task.output_missing
                || crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Failed))
                && task_action_allowed(task, "retry"),
        );
        window.set_can_open_folder(task_action_allowed(task, "open_folder"));
        window.set_status(crate::task_status_label(&task.status).into());
        window.set_transfer(crate::format_transfer(task, active_speed).into());
        window.set_progress(crate::task_progress(task));
        window.set_segments(ModelRc::new(VecModel::from(crate::build_segment_blocks(
            task,
        ))));
        window.set_connections(crate::format_connection_summary(task).into());
        let rows = crate::build_connection_rows(task);
        window.set_hidden_connections((task.connection_parts.len() - rows.len()) as i32);
        window.set_connection_rows(ModelRc::new(VecModel::from(rows)));
        let telemetry = summarize_task_telemetry(task);
        window.set_mirror_telemetry(telemetry.mirror_summary.into());
        window.set_checksum_badge(telemetry.checksum_badge.into());
        window.set_checksum_tone(telemetry.checksum_tone.into());
        window.set_av_badge(telemetry.av_badge.into());
        window.set_av_tone(telemetry.av_tone.into());
        window.set_av_detail(telemetry.av_detail.into());
        window.set_source_page_url(task.source_page_url.trim().into());
        window.set_diagnostic(if task.output_missing {
            "找不到已下载的文件，请检查保存位置或重新下载。".into()
        } else {
            [
                task.error_message.as_deref().unwrap_or_default(),
                &task.error_hint,
            ]
            .join(" ")
            .trim()
            .into()
        });
        let speeds = crate::speed_stats::summarize(active_speed, &task.speed_history);
        window.set_current_speed(crate::format_speed(speeds.current).into());
        window.set_peak_speed(crate::format_speed(speeds.peak).into());
        window.set_average_speed(crate::format_speed(speeds.average).into());
        let maximum = task.speed_history.iter().copied().max().unwrap_or(1).max(1) as f32;
        window.set_speed_history(ModelRc::new(VecModel::from(
            task.speed_history
                .iter()
                .rev()
                .take(120)
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|value| value as f32 / maximum)
                .collect::<Vec<_>>(),
        )));
        if !self.details_full_log.get() && !task.log_tail.is_empty() {
            let next = task.log_tail.join("\n");
            if window.get_logs().as_str() != next {
                window.set_logs(next.into());
            }
        }
    }
}
