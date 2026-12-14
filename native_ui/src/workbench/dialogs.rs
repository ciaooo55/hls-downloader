//! Dialogs.

use super::*;

impl Workbench {
    pub(super) fn open_resource_tools(self: &Rc<Self>, mode: &str) {
        let directory = match self.settings_response.borrow().as_ref() {
            Some(CorePipeResponse::Settings { download_dir, .. }) => download_dir.clone(),
            _ => String::new(),
        };
        let request_owner = Rc::downgrade(self);
        let batch_owner = Rc::downgrade(self);
        let id_owner = Rc::downgrade(self);
        let request = Rc::new(move |request| {
            request_owner.upgrade().is_some_and(|this| {
                this.enqueue(
                    &this.resource_commands,
                    WorkbenchJob::Request(Box::new(request)),
                )
            })
        });
        let batch = Rc::new(move |commands| {
            batch_owner.upgrade().is_some_and(|this| {
                this.enqueue(
                    &this.resource_commands,
                    WorkbenchJob::Batch(this.id(), commands),
                )
            })
        });
        let id = Rc::new(move || id_owner.upgrade().map_or(0, |this| this.id()));
        match ResourceTools::new(mode, &directory, &self.window, request, batch, id) {
            Ok(tools) => {
                tools.set_queues(&self.queue_profiles());
                if let Some(previous) = self.tools.borrow_mut().replace(tools.clone()) {
                    let _ = previous.window.hide();
                }
                let _ = tools.window.show();
                native_window::prepare_dialog(
                    &tools.window,
                    true,
                    true,
                    native_window::hwnd(self.window.window()),
                );
            }
            Err(error) => self.show_notice("error", error.to_string()),
        }
    }

    pub(super) fn open_queues(self: &Rc<Self>) {
        let in_flight_profiles = self
            .queue_save
            .borrow()
            .as_ref()
            .map(|in_flight| in_flight.saved_profiles.clone());
        let profiles = if let Some(saved) = in_flight_profiles.clone() {
            saved
        } else {
            match self.settings_response.borrow().as_ref() {
                Some(CorePipeResponse::Settings { queue_profiles, .. }) => queue_profiles.clone(),
                _ => {
                    let request_id = self.id();
                    if self.request(CorePipeRequest::LoadSettings { request_id }) {
                        self.queues_open_id.set(Some(request_id));
                    } else {
                        self.queues_open_id.set(None);
                    }
                    return;
                }
            }
        };
        self.queues_open_id.set(None);
        if let Some(previous) = self.queues.borrow().as_ref() {
            let _ = previous.window.hide();
        }
        let Ok(editor) = QueueEditor::new(
            profiles,
            &self.window,
            !self.state.borrow().selected.is_empty(),
        ) else {
            return;
        };
        if in_flight_profiles.is_some() {
            editor.window.set_busy(true);
        }
        let weak = Rc::downgrade(self);
        editor.window.on_select_profile(move |index| {
            if let Some(this) = weak.upgrade() {
                if let Some(editor) = this.queues.borrow_mut().as_mut() {
                    if let Err(error) = editor.select(index.max(0) as usize) {
                        editor.window.set_status_tone("warning".into());
                        editor.window.set_status(error.into());
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.on_toggle_day(move |day| {
            if let Some(this) = weak.upgrade() {
                if let Some(editor) = this.queues.borrow_mut().as_mut() {
                    editor.toggle_day(day);
                }
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.on_action(move |action| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let mut queues = this.queues.borrow_mut();
            let Some(editor) = queues.as_mut() else {
                return;
            };
            if editor.window.get_busy() {
                return;
            }
            if matches!(action.as_str(), "save" | "assign") {
                match editor.values() {
                    Ok((profiles, queue_id)) => {
                        let Ok(encoded_profiles) = serde_json::to_value(&profiles) else {
                            editor.window.set_status_tone("error".into());
                            editor.window.set_status("无法序列化队列配置".into());
                            return;
                        };
                        let id = this.id();
                        let assignment = (action == "assign").then(|| {
                            (
                                this.state.borrow().selected.iter().cloned().collect(),
                                queue_id,
                            )
                        });
                        let values = std::collections::BTreeMap::from([(
                            "queue_profiles".to_owned(),
                            encoded_profiles,
                        )]);
                        if this.request(CorePipeRequest::StoreSettings {
                            request_id: id,
                            values,
                        }) {
                            *this.queue_save.borrow_mut() = Some(QueueSave {
                                request_id: id,
                                saved_profiles: profiles,
                                assignment,
                            });
                            editor.window.set_busy(true);
                        } else {
                            editor.window.set_status_tone("error".into());
                            editor.window.set_status("命令队列已满，请稍后重试".into());
                        }
                    }
                    Err(error) => {
                        editor.window.set_status_tone("warning".into());
                        editor.window.set_status(error.into())
                    }
                }
            } else if let Err(error) = editor.edit(&action) {
                editor.window.set_status_tone("warning".into());
                editor.window.set_status(error.into());
            }
        });
        let _ = editor.window.show();
        native_window::prepare_dialog(
            &editor.window,
            true,
            true,
            native_window::hwnd(self.window.window()),
        );
        *self.queues.borrow_mut() = Some(editor);
    }

    pub(super) fn open_settings(self: &Rc<Self>, response: &CorePipeResponse) {
        self.settings_open_id.set(None);
        if self.settings_save_id.get().is_some() {
            let pending = self
                .settings
                .borrow()
                .as_ref()
                .map(|editor| editor.window.clone_strong());
            if let Some(window) = pending {
                window.set_busy(true);
                let _ = window.show();
                native_window::prepare_dialog(
                    &window,
                    true,
                    true,
                    native_window::hwnd(self.window.window()),
                );
                return;
            }
        }
        if let Some(previous) = self.settings.borrow().as_ref() {
            let _ = previous.window.hide();
        }
        let Ok(editor) = SettingsEditor::new(response, &self.window) else {
            return;
        };
        let weak = Rc::downgrade(self);
        editor.window.on_group_selected(move |group| {
            if let Some(this) = weak.upgrade() {
                if let Some(editor) = this.settings.borrow().as_ref() {
                    if let Some(group) = crate::settings_editor::SettingsGroup::from_label(&group) {
                        editor.render(group);
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.on_edited(move |key, value| {
            if let Some(this) = weak.upgrade() {
                if let Some(editor) = this.settings.borrow_mut().as_mut() {
                    if let Err(error) = editor.edit(&key, &value) {
                        editor.window.set_status_tone("warning".into());
                        editor.window.set_status(error.into());
                    } else {
                        sync_settings_edit_status(editor);
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.on_site_rule_edited(move |index, key, value| {
            if let Some(this) = weak.upgrade() {
                if let Some(editor) = this.settings.borrow_mut().as_mut() {
                    editor.edit_rule(index, &key, &value);
                    sync_settings_edit_status(editor);
                }
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.on_site_rule_action(move |index, action| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this
                .settings
                .borrow()
                .as_ref()
                .is_some_and(|editor| editor.window.get_busy())
            {
                return;
            }
            if action.as_str() == "folder" {
                let owner = {
                    let settings = this.settings.borrow();
                    let Some(editor) = settings.as_ref() else {
                        return;
                    };
                    native_window::hwnd(editor.window.window())
                };
                // Drop RefCell borrow before Win32 modal folder loop pumps timers/IPC.
                let picked = file_dialogs::folder(owner, "");
                let mut settings = this.settings.borrow_mut();
                let Some(editor) = settings.as_mut() else {
                    return;
                };
                match picked {
                    Ok(Some(path)) => {
                        editor.edit_rule(index, "directory", &path);
                        sync_settings_edit_status(editor);
                    }
                    Err(error) => {
                        editor.window.set_status_tone("warning".into());
                        editor.window.set_status(error.into());
                    }
                    _ => {}
                }
                return;
            }
            let mut settings = this.settings.borrow_mut();
            let Some(editor) = settings.as_mut() else {
                return;
            };
            let is_credentials = action.as_str() == "credentials";
            let result = match action.as_str() {
                "credentials" => editor
                    .credential_host(index)
                    .map(|host| this.open_service_settings("credentials", &host)),
                action => editor.rule_action(index, action),
            };
            if let Err(error) = result {
                editor.window.set_status_tone("warning".into());
                editor.window.set_status(error.into());
            } else if !is_credentials {
                sync_settings_edit_status(editor);
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.on_action(move |action| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let mut settings = this.settings.borrow_mut();
            let Some(editor) = settings.as_mut() else {
                return;
            };
            if (editor.window.get_busy() || this.settings_save_id.get().is_some())
                && action != "close"
            {
                return;
            }
            match action.as_str() {
                "close" => {
                    editor.discard_unsaved_secrets();
                    let _ = editor.window.hide();
                }
                "save" => {
                    if this
                        .service_settings
                        .borrow()
                        .as_ref()
                        .is_some_and(|service| service.window.get_busy())
                    {
                        editor.window.set_status_tone("warning".into());
                        editor
                            .window
                            .set_status("请等待服务配置或登录信息保存完成".into());
                        return;
                    }
                    match editor.storage_changes() {
                        Ok(values) => {
                            let id = this.id();
                            if this.request(CorePipeRequest::StoreSettings {
                                request_id: id,
                                values,
                            }) {
                                this.settings_save_id.set(Some(id));
                                editor.window.set_busy(true);
                            } else {
                                editor.window.set_status_tone("error".into());
                                editor.window.set_status("命令队列已满，请稍后重试".into());
                            }
                        }
                        Err(error) => {
                            editor.window.set_status_tone("warning".into());
                            editor.window.set_status(error.into())
                        }
                    }
                }
                "preview_sound" => hls_client::completion_sound(),
                "extension" => {
                    if let Some(system) = this.system.borrow().as_ref() {
                        system.show("browser");
                    }
                }
                "subtitle" => this.open_service_settings("subtitle", ""),
                "default_cookie" => this.open_service_settings("credentials", ""),
                value if value.starts_with("folder:") => {
                    let key = value.strip_prefix("folder:").unwrap_or("");
                    let owner = native_window::hwnd(editor.window.window());
                    // Drop RefCell borrow before Win32 modal folder loop pumps timers/IPC.
                    drop(settings);
                    let picked = file_dialogs::folder(owner, "");
                    let mut settings = this.settings.borrow_mut();
                    let Some(editor) = settings.as_mut() else {
                        return;
                    };
                    match picked {
                        Ok(Some(path)) => {
                            if let Err(error) = editor.edit(key, &path) {
                                editor.window.set_status_tone("warning".into());
                                editor.window.set_status(error.into());
                            } else {
                                sync_settings_edit_status(editor);
                            }
                            editor.render(editor.selected_group());
                        }
                        Err(error) => {
                            editor.window.set_status_tone("warning".into());
                            editor.window.set_status(error.into());
                        }
                        _ => {}
                    }
                }
                other => hls_client::record_runtime_log(
                    "ui_unknown_action",
                    serde_json::json!({ "window": "settings", "action": other }),
                ),
            }
        });
        let weak = Rc::downgrade(self);
        editor.window.window().on_close_requested(move || {
            if let Some(this) = weak.upgrade() {
                if let Some(editor) = this.settings.borrow_mut().as_mut() {
                    editor.discard_unsaved_secrets();
                }
            }
            slint::CloseRequestResponse::HideWindow
        });
        let _ = editor.window.show();
        native_window::prepare_dialog(
            &editor.window,
            true,
            true,
            native_window::hwnd(self.window.window()),
        );
        *self.settings.borrow_mut() = Some(editor);
    }
}
