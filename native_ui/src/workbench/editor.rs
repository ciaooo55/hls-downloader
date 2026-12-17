//! Editor.

use super::*;

pub(super) fn hide_task_editor(editor: &TaskEditorWindow) {
    #[cfg(windows)]
    {
        const DESTROY_ON_HIDE: &str = "SLINT_DESTROY_WINDOW_ON_HIDE";
        if std::env::var_os(DESTROY_ON_HIDE).is_none() {
            // 新建窗口会被重建；先卸载旧 HWND 的 AccessKit，再释放界面根组件。
            std::env::set_var(DESTROY_ON_HIDE, "1");
            let result = editor.hide();
            std::env::remove_var(DESTROY_ON_HIDE);
            let _ = result;
            return;
        }
    }
    let _ = editor.hide();
}

impl Workbench {
    pub(super) fn reject_pending_editor_handoff(&self) {
        if let Some(offer) = self.editor_handoff.borrow_mut().take() {
            if offer.handoff_id.is_empty() {
                return;
            }
            let mut in_flight = false;
            for entry in self.editor_submitting_handoffs.borrow_mut().values_mut() {
                if entry.handoff_id == offer.handoff_id {
                    entry.abandoned = true;
                    in_flight = true;
                }
            }
            if !in_flight {
                self.send(CoreCommand::RejectHandoff {
                    handoff_id: offer.handoff_id,
                    suppress_site_kind: false,
                });
            }
        }
    }

    /// mode：`new`（单条）、`batch`（批量添加）、`curl`（导入 cURL），与 TaskEditorWindow.mode 一致。
    /// 把探测结果分到“清晰度”和“音轨”两个下拉；音轨不占清晰度选项。
    pub(super) fn set_probed_variants(
        &self,
        editor: &TaskEditorWindow,
        variants: &[StreamVariant],
    ) {
        let (audio, video): (Vec<_>, Vec<_>) = variants
            .iter()
            .cloned()
            .partition(|variant| variant.kind == "audio");
        editor.set_variants(ModelRc::new(VecModel::from(
            video
                .iter()
                .map(|variant| variant.label.clone().into())
                .collect::<Vec<slint::SharedString>>(),
        )));
        editor.set_variant_index(0);
        *self.editor_variants.borrow_mut() = video;

        let audio: Vec<_> = audio
            .into_iter()
            .filter(|track| !track.name.trim().is_empty())
            .collect();
        let mut labels: Vec<slint::SharedString> = Vec::new();
        let mut names: Vec<slint::SharedString> = Vec::new();
        if !audio.is_empty() {
            labels.push("自动选择".into());
            names.push("".into());
            for track in &audio {
                labels.push(track.label.clone().into());
                names.push(track.name.trim().into());
            }
            let current = editor.get_preferred_audio();
            let current = current.trim();
            let index = names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(current))
                .unwrap_or_else(|| {
                    // 手输的语言代码（如 en）不在音轨名里，保留为一个选项。
                    labels.push(current.into());
                    names.push(current.into());
                    names.len() - 1
                });
            editor.set_audio_index(index as i32);
        } else {
            editor.set_audio_index(0);
        }
        editor.set_audio_labels(ModelRc::new(VecModel::from(labels)));
        editor.set_audio_names(ModelRc::new(VecModel::from(names)));
    }

    pub(super) fn open_editor(self: &Rc<Self>, mode: &str) {
        self.open_editor_with_prefill(mode, mode == "new");
    }

    pub(super) fn open_editor_with_prefill(
        self: &Rc<Self>,
        mode: &str,
        allow_passive_clipboard: bool,
    ) {
        if self.settings_response.borrow().is_none() {
            self.request(CorePipeRequest::LoadSettings {
                request_id: self.id(),
            });
        }
        self.reject_pending_editor_handoff();
        if let Some(previous) = self.editor.borrow().as_ref() {
            hide_task_editor(previous);
        }
        let Ok(editor) = TaskEditorWindow::new() else {
            return;
        };
        native_window::inherit_appearance(&editor, &self.window);
        editor.set_mode(
            match mode {
                "batch" | "curl" => mode,
                _ => "new",
            }
            .into(),
        );
        if let Some(CorePipeResponse::Settings { download_dir, .. }) =
            self.settings_response.borrow().as_ref()
        {
            editor.set_download_dir(download_dir.clone().into());
        }
        #[cfg(not(test))]
        if allow_passive_clipboard {
            if let Ok(hls_client::file_transfer::ClipboardContent::Text(text)) =
                hls_client::file_transfer::read_clipboard()
            {
                apply_passive_clipboard_prefill(&editor, &text);
            }
        }
        #[cfg(test)]
        let _ = allow_passive_clipboard;
        self.sync_editor_queues(&editor, None);
        update_batch_preview(&editor);
        let has_advanced = editor.get_has_advanced_values();
        editor.set_advanced_expanded(has_advanced);
        self.editor_id.set(self.id());
        self.editor_variants.borrow_mut().clear();
        let weak = Rc::downgrade(self);
        editor.on_action(move |action| {
            if let Some(this) = weak.upgrade() {
                this.editor_action(action.as_str());
            }
        });
        let weak = Rc::downgrade(self);
        let editor_weak_url = editor.as_weak();
        editor.on_url_edited(move |_| {
            let (Some(this), Some(editor)) = (weak.upgrade(), editor_weak_url.upgrade()) else {
                return;
            };
            editor.set_result("".into());
            if editor.get_mode() == "batch" {
                update_batch_preview(&editor);
                return;
            }
            if editor.get_suggested_filename() {
                editor.set_filename("".into());
                editor.set_suggested_filename(false);
            }
            if !editor.get_manual_kind() {
                editor.set_kind("自动识别".into());
            }
            this.set_probed_variants(&editor, &[]);
        });
        let weak = Rc::downgrade(self);
        editor.on_queue_selected(move |index| {
            if let Some(this) = weak.upgrade() {
                let queue_id =
                    crate::queue_editor::queue_id_at(&this.editor_queues.borrow(), index);
                if let Some(editor) = this.editor.borrow().as_ref() {
                    editor.set_queue_id(queue_id.into());
                }
            }
        });
        let weak = Rc::downgrade(self);
        let editor_weak = editor.as_weak();
        editor.window().on_close_requested(move || {
            if let Some(this) = weak.upgrade() {
                this.reject_pending_editor_handoff();
            }
            if let Some(editor) = editor_weak.upgrade() {
                editor.set_cookie("".into());
                editor.set_headers("".into());
                if editor.get_mode().as_str() == "curl" {
                    editor.set_url("".into());
                }
                hide_task_editor(&editor);
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
        let _ = editor.show();
        native_window::prepare_dialog(
            &editor,
            true,
            true,
            native_window::hwnd(self.window.window()),
        );
        *self.editor.borrow_mut() = Some(editor);
    }

    pub(super) fn editor_action(&self, action: &str) {
        if action == "folder" || action == "body_file" {
            let (owner, current_dir) = {
                let editor = self.editor.borrow();
                let Some(editor) = editor.as_ref() else {
                    return;
                };
                (
                    native_window::hwnd(editor.window()),
                    editor.get_download_dir(),
                )
            };
            if action == "folder" {
                let picked = file_dialogs::folder(owner, current_dir.as_str());
                let editor = self.editor.borrow();
                let Some(editor) = editor.as_ref() else {
                    return;
                };
                match picked {
                    Ok(Some(path)) => editor.set_download_dir(path.into()),
                    Err(error) => {
                        editor.set_result_tone("error".into());
                        editor.set_result(error.into());
                    }
                    _ => {}
                }
            } else {
                let picked = file_dialogs::files(owner, file_dialogs::FileDialog::RequestBody);
                let editor = self.editor.borrow();
                let Some(editor) = editor.as_ref() else {
                    return;
                };
                match picked {
                    Ok(paths) => {
                        if let Some(path) = paths.first() {
                            editor.set_body_path(path.clone().into());
                        }
                    }
                    Err(error) => {
                        editor.set_result_tone("error".into());
                        editor.set_result(error.into());
                    }
                }
            }
            return;
        }
        let editor = self.editor.borrow();
        let Some(editor) = editor.as_ref() else {
            return;
        };
        if editor.get_busy() && matches!(action, "probe" | "create") {
            return;
        }
        match action {
            "close" => {
                self.reject_pending_editor_handoff();
                hide_task_editor(editor);
                editor.set_cookie("".into());
                editor.set_headers("".into());
                if editor.get_mode().as_str() == "curl" {
                    editor.set_url("".into());
                }
            }
            "probe" | "create" => {
                let result = editor_spec(
                    editor,
                    &self.editor_variants.borrow(),
                    self.editor_handoff.borrow().as_ref(),
                );
                let spec = match result {
                    Ok(spec) => spec,
                    Err(error) => {
                        if error.advanced {
                            editor.set_advanced_expanded(true);
                        }
                        editor.set_result_tone("warning".into());
                        editor.set_result(error.message.into());
                        return;
                    }
                };
                let request_id = self.editor_id.get();
                let submitted = if action == "probe" {
                    let probe_url = if editor.get_mode().as_str() == "curl" {
                        let Some(extracted) = extract_curl_probe_url(&spec.url) else {
                            editor.set_result_tone("warning".into());
                            editor.set_result("未能从 cURL 命令中识别出有效链接".into());
                            return;
                        };
                        extracted
                    } else {
                        spec.url.clone()
                    };
                    let probe_spec = TaskSpec {
                        url: probe_url.clone(),
                        ..spec
                    };
                    let request = CorePipeRequest::Command {
                        request_id,
                        command: CoreCommand::ProbeUrl {
                            url: probe_url,
                            spec: Some(probe_spec),
                        },
                    };
                    self.enqueue(
                        &self.editor_commands.borrow(),
                        WorkbenchJob::Request(Box::new(request)),
                    )
                } else {
                    let pending_handoff = self
                        .editor_handoff
                        .borrow()
                        .clone()
                        .filter(|offer| !offer.handoff_id.is_empty());
                    let mode = editor.get_mode().to_string();
                    let mut batch_submit: Option<SubmittedBatch> = None;
                    let commands = match mode.as_str() {
                        "curl" => {
                            let mut cmds = Vec::new();
                            if let Some(ref offer) = pending_handoff {
                                cmds.push(CoreCommand::RejectHandoff {
                                    handoff_id: offer.handoff_id.clone(),
                                    suppress_site_kind: false,
                                });
                            }
                            cmds.push(CoreCommand::ImportCurl {
                                command: editor.get_url().to_string(),
                                options: spec,
                            });
                            cmds
                        }
                        "batch" => {
                            let raw_url = editor.get_url().to_string();
                            let expansion = crate::wildcard::expand_batch(
                                &raw_url,
                                crate::wildcard::MAX_BATCH_URLS,
                            );
                            if expansion.urls.is_empty() {
                                editor.set_result_tone("warning".into());
                                editor.set_result("请输入下载地址".into());
                                return;
                            }
                            if expansion.truncated {
                                let (warning, _, _) = expansion.preview_status();
                                editor.set_result_tone("warning".into());
                                editor.set_result(warning.into());
                                return;
                            }
                            batch_submit = Some(SubmittedBatch {
                                raw_url,
                                urls: expansion.urls.clone(),
                            });
                            let mut cmds = Vec::with_capacity(expansion.urls.len() + 1);
                            if let Some(ref offer) = pending_handoff {
                                cmds.push(CoreCommand::RejectHandoff {
                                    handoff_id: offer.handoff_id.clone(),
                                    suppress_site_kind: false,
                                });
                            }
                            cmds.extend(expansion.urls.into_iter().map(|url| {
                                CoreCommand::CreateTask {
                                    spec: TaskSpec {
                                        url,
                                        ..spec.clone()
                                    },
                                }
                            }));
                            cmds
                        }
                        _ => {
                            if let Some(ref offer) = pending_handoff {
                                vec![CoreCommand::AcceptHandoff {
                                    handoff_id: offer.handoff_id.clone(),
                                    filename: spec.filename.clone(),
                                    download_dir: spec.download_dir.clone(),
                                    allow_duplicate: spec.allow_duplicate,
                                    trusted_ui: true,
                                    start_paused: spec.start_paused,
                                    queue_id: spec.queue_id.clone(),
                                    spec_override: Some(Box::new(spec)),
                                }]
                            } else {
                                vec![CoreCommand::CreateTask { spec }]
                            }
                        }
                    };
                    let ok = self.enqueue(
                        &self.editor_commands.borrow(),
                        WorkbenchJob::Batch(request_id, commands),
                    );
                    if ok {
                        if let Some(submitted_batch) = batch_submit {
                            self.editor_batch_submit
                                .borrow_mut()
                                .insert(request_id, submitted_batch);
                        }
                        if matches!(mode.as_str(), "curl" | "batch") {
                            self.editor_handoff.borrow_mut().take();
                        } else if let Some(offer) = pending_handoff {
                            self.editor_submitting_handoffs.borrow_mut().insert(
                                request_id,
                                SubmittingHandoff {
                                    handoff_id: offer.handoff_id,
                                    abandoned: false,
                                },
                            );
                        }
                    }
                    ok
                };
                editor.set_busy(submitted);
                if !submitted {
                    editor.set_result_tone("error".into());
                    editor.set_result(self.window.get_notice());
                }
            }
            _ => {}
        }
    }
}

pub(super) fn http_origin(raw: &str) -> Option<(String, String, u16)> {
    let trimmed = raw.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80u16,
        "https" => 443u16,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() {
        return None;
    }
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (ipv6, tail) = after_bracket.split_once(']')?;
        if ipv6.is_empty() {
            return None;
        }
        let port = if tail.is_empty() {
            default_port
        } else {
            let port_str = tail.strip_prefix(':')?;
            port_str.parse::<u16>().ok().filter(|&p| p > 0)?
        };
        (format!("[{}]", ipv6.to_ascii_lowercase()), port)
    } else if let Some((h, port_str)) = host_port.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        (h.to_ascii_lowercase(), port)
    } else {
        (host_port.to_ascii_lowercase(), default_port)
    };
    Some((scheme, host, port))
}

pub(super) fn same_http_origin(left: &str, right: &str) -> bool {
    match (http_origin(left), http_origin(right)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

pub(super) fn editor_spec(
    editor: &TaskEditorWindow,
    variants: &[StreamVariant],
    handoff: Option<&hls_client::ResourceOffer>,
) -> Result<TaskSpec, EditorValidationError> {
    let url = editor.get_url().trim().to_owned();
    if url.is_empty() {
        return Err(EditorValidationError {
            message: "请输入下载地址".into(),
            advanced: false,
        });
    }
    // Only explicit stream choices are forwarded. Core classifies every other URL
    // independently (signed URLs, live, FTP, SFTP); a batch must not inherit a guess.
    let kind = match editor_kind(editor.get_kind().as_str()) {
        Some(kind @ (ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live)) => kind,
        _ => ResourceKind::File,
    };
    let mut headers = std::collections::BTreeMap::new();
    for line in editor
        .get_headers()
        .lines()
        .filter(|line| !line.trim().is_empty())
    {
        let Some((name, value)) = line.split_once(':') else {
            return Err(EditorValidationError {
                message: "请求头应为 Name: Value".into(),
                advanced: true,
            });
        };
        if name.trim().is_empty() {
            return Err(EditorValidationError {
                message: "请求头名称不能为空".into(),
                advanced: true,
            });
        }
        headers.insert(name.trim().to_owned(), value.trim().to_owned());
    }
    if !editor.get_cookie().trim().is_empty() {
        headers.insert("Cookie".into(), editor.get_cookie().trim().to_owned());
    }
    let probed_variant = variants
        .get(editor.get_variant_index().max(0) as usize)
        .filter(|value| value.kind != "handoff");
    let mut spec = TaskSpec {
        url,
        resource_kind: kind,
        filename: editor.get_filename().trim().into(),
        download_dir: editor.get_download_dir().trim().into(),
        request_method: editor.get_method().into(),
        headers,
        body_path: editor.get_body_path().trim().into(),
        concurrency: editor.get_concurrency().max(0) as u32,
        speed_limit_kib: editor.get_speed_limit().max(0) as u32,
        checksum: (!editor.get_checksum().trim().is_empty())
            .then(|| editor.get_checksum().trim().into()),
        mirrors: editor
            .get_mirrors()
            .split('|')
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .collect(),
        proxy: editor.get_proxy().trim().into(),
        preferred_bandwidth: probed_variant.map_or(0, |value| value.bandwidth),
        preferred_height: probed_variant.map_or(0, |value| value.height),
        preferred_variant_id: probed_variant
            .map(|value| value.name.trim().to_owned())
            .unwrap_or_default(),
        preferred_audio: editor.get_preferred_audio().into(),
        scheduled_start_at: editor.get_start_at().trim().into(),
        scheduled_stop_at: editor.get_stop_at().trim().into(),
        queue_id: {
            let raw = editor.get_queue_id();
            let queue_id = raw.trim();
            if queue_id.is_empty() {
                hls_client::DEFAULT_QUEUE_ID.into()
            } else {
                queue_id.into()
            }
        },
        allow_duplicate: editor.get_allow_duplicate(),
        start_paused: editor.get_start_paused(),
        ..Default::default()
    };
    if editor.get_mode().as_str() == "new" {
        if let Some(offer) = handoff {
            spec.source_page_url = offer.source_page_url.clone();
            if same_http_origin(&spec.url, &offer.url) {
                spec.credential_ref = offer.credential_ref.clone();
                spec.replay_context_ref = offer.replay_context_ref.clone();
            }
            if spec.url.trim() == offer.url.trim() {
                spec.audio_url = offer.audio_url.clone();
                spec.mime_type = offer.mime_type.clone();
                spec.resource_key = offer.resource_key.clone();
                spec.expected_size = if offer.local_source_path.is_some() {
                    Some(offer.size)
                } else {
                    (offer.audio_url.trim().is_empty() && offer.size > 0).then_some(offer.size)
                };
                match probed_variant {
                    None => {
                        spec.preferred_variant_id = offer.preferred_variant_id.clone();
                        spec.preferred_height = offer.preferred_height;
                        spec.preferred_bandwidth = offer.preferred_bandwidth;
                    }
                    Some(probed) => {
                        if spec.preferred_variant_id.is_empty()
                            && probed.height == offer.preferred_height
                            && probed.bandwidth == offer.preferred_bandwidth
                        {
                            spec.preferred_variant_id = offer.preferred_variant_id.clone();
                        }
                    }
                }
            }
        }
    }
    Ok(spec)
}
