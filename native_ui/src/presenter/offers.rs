//! Offers.

use crate::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuickDownloadPlan {
    pub(crate) handoff_id: String,
    pub(crate) filename: String,
    pub(crate) download_dir: String,
    pub(crate) queue_id: String,
}

pub(crate) fn evaluate_quick_download(
    offer: &ResourceOffer,
    settings: &PresenterSettings,
    known_tasks: &[TaskSnapshot],
    known_task_variants: &HashMap<String, VariantSelection>,
) -> Option<QuickDownloadPlan> {
    if !settings.quick_download_enabled {
        return None;
    }
    if offer.handoff_id.trim().is_empty() {
        return None;
    }
    let raw_filename = if offer.filename.trim().is_empty() {
        filename_from_url(&offer.url)
    } else {
        offer.filename.clone()
    };
    let filename = confirmed_filename(&raw_filename).ok()?.to_owned();
    let category = download_category(&filename, "", offer.resource_kind);
    let download_dir = settings.directory_for(category);
    if find_duplicate_match_with_remux(
        known_tasks,
        known_task_variants,
        offer,
        &download_dir,
        &filename,
        settings.hls_remux_ts_to_mp4,
    )
    .is_some()
    {
        return None;
    }
    target_check::check_target(&download_dir, &filename, false).ok()?;
    Some(QuickDownloadPlan {
        handoff_id: offer.handoff_id.clone(),
        filename,
        download_dir,
        queue_id: hls_client::DEFAULT_QUEUE_ID.into(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OfferPresentJob {
    Claim {
        handoff_id: String,
    },
    Report {
        handoff_id: String,
        shown: bool,
    },
    TransferToWorkbench {
        handoff_id: String,
        ok: bool,
        presenter_id: String,
    },
}

#[derive(Clone)]
pub(crate) enum OfferPresentOutcome {
    Claimed {
        handoff_id: String,
    },
    ClaimFailed {
        handoff_id: String,
        restored: Option<(VecDeque<ResourceOffer>, HashMap<String, VariantSelection>)>,
    },
    ReportFallback {
        handoff_id: String,
    },
}

pub(crate) const OFFER_WORKER_IDLE_REFRESH: Duration = Duration::from_secs(90);

pub(crate) struct OfferPresentClient<C> {
    pub(crate) inner: Option<(C, std::time::Instant)>,
}

impl<C> Default for OfferPresentClient<C> {
    fn default() -> Self {
        Self { inner: None }
    }
}

impl<C> OfferPresentClient<C> {
    pub(crate) fn run_with<T>(
        &mut self,
        now: std::time::Instant,
        mut connect: impl FnMut() -> Result<C, String>,
        mut op: impl FnMut(&mut C) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.inner.as_ref().is_some_and(|(_, last_used)| {
            now.saturating_duration_since(*last_used) >= OFFER_WORKER_IDLE_REFRESH
        }) {
            self.inner = None;
        }
        let (mut active, used_cached) = match self.inner.take() {
            Some((existing, _)) => (existing, true),
            None => (connect()?, false),
        };
        match op(&mut active) {
            Ok(value) => {
                self.inner = Some((active, std::time::Instant::now().max(now)));
                Ok(value)
            }
            Err(error) if !used_cached => Err(error),
            Err(_) => {
                let mut fresh = connect()?;
                let value = op(&mut fresh)?;
                self.inner = Some((fresh, std::time::Instant::now().max(now)));
                Ok(value)
            }
        }
    }
}

pub(crate) fn default_offer_present_executor(
) -> impl FnMut(OfferPresentJob) -> Option<OfferPresentOutcome> + Send + 'static {
    let mut client = OfferPresentClient::<CoreIpcClient>::default();
    move |job| {
        let send_present = |client: &mut OfferPresentClient<CoreIpcClient>,
                            handoff_id: String,
                            ok: bool,
                            presenter_id: String|
         -> Result<(), String> {
            let req = CorePipeRequest::Command {
                request_id: crate::core_feedback::next_request_id(),
                command: CoreCommand::PresentHandoff {
                    handoff_id,
                    ok,
                    presenter_id,
                },
            };
            match client.run_with(std::time::Instant::now(), CoreIpcClient::connect, |conn| {
                conn.request(&req)
            })? {
                CorePipeResponse::Events { .. } => Ok(()),
                CorePipeResponse::Error { message, .. } => Err(message),
                other => Err(format!("unexpected Core command response: {other:?}")),
            }
        };

        match job {
            OfferPresentJob::Claim { handoff_id } => {
                if send_present(&mut client, handoff_id.clone(), true, presenter_id().into())
                    .is_ok()
                {
                    Some(OfferPresentOutcome::Claimed { handoff_id })
                } else {
                    let restored = client
                        .run_with(std::time::Instant::now(), CoreIpcClient::connect, |conn| {
                            conn.query_handoffs(None, None, false)
                        })
                        .ok()
                        .map(decode_handoff_state);
                    Some(OfferPresentOutcome::ClaimFailed {
                        handoff_id,
                        restored,
                    })
                }
            }
            OfferPresentJob::Report { handoff_id, shown } => {
                let reported = send_present(
                    &mut client,
                    handoff_id.clone(),
                    shown,
                    presenter_id().into(),
                )
                .is_ok();
                (!shown && reported).then_some(OfferPresentOutcome::ReportFallback { handoff_id })
            }
            OfferPresentJob::TransferToWorkbench {
                handoff_id,
                ok,
                presenter_id,
            } => {
                let _ = send_present(&mut client, handoff_id, ok, presenter_id);
                None
            }
        }
    }
}

pub(crate) fn spawn_offer_present_worker_with_rx(
    rx: mpsc::Receiver<OfferPresentJob>,
    mut execute: impl FnMut(OfferPresentJob) -> Option<OfferPresentOutcome> + Send + 'static,
    mut notify: impl FnMut(OfferPresentOutcome) -> bool + Send + 'static,
) {
    thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            if let Some(outcome) = execute(job) {
                if !notify(outcome) {
                    break;
                }
            }
        }
    });
}

pub(crate) fn show_next_offer(window: &slint::Weak<ConfirmWindow>, state: &EventLoopState) {
    let Some(item) = window.upgrade() else {
        return;
    };
    let Some(offer) = state
        .pending
        .lock()
        .ok()
        .and_then(|items| items.front().cloned())
    else {
        if let Ok(mut active) = state.active_handoff.lock() {
            *active = None;
        }
        if let Ok(mut claiming) = state.claiming_handoff.lock() {
            *claiming = None;
        }
        state.disk_space_probe.cancel_in_flight();
        let _ = item.hide();
        return;
    };
    let already_active = state
        .active_handoff
        .lock()
        .map(|active| active.as_deref() == Some(offer.handoff_id.as_str()))
        .unwrap_or(false);
    if already_active {
        return;
    }
    let had_stale_active = state
        .active_handoff
        .lock()
        .map(|mut active| active.take().is_some())
        .unwrap_or(false);
    if had_stale_active {
        let _ = item.hide();
    }
    if state
        .claiming_handoff
        .lock()
        .map(|claiming| claiming.as_deref() == Some(offer.handoff_id.as_str()))
        .unwrap_or(false)
    {
        return;
    }
    let settings_snapshot = state
        .presenter_settings
        .lock()
        .map(|settings| settings.clone())
        .unwrap_or_default();
    let variants_snapshot = state
        .known_task_variants
        .lock()
        .map(|variants| variants.clone())
        .unwrap_or_default();
    let tasks_snapshot = state
        .known_tasks
        .lock()
        .map(|tasks| tasks.tasks().to_vec())
        .unwrap_or_default();
    let already_failed_quick = state
        .quick_failed
        .lock()
        .map(|failed| failed.contains(&offer.handoff_id))
        .unwrap_or(false);
    if !already_failed_quick {
        if let Some(plan) = evaluate_quick_download(
            &offer,
            &settings_snapshot,
            &tasks_snapshot,
            &variants_snapshot,
        ) {
            trace(&format!(
                "quick download auto-accepting handoff {} ({})",
                plan.handoff_id, plan.filename
            ));
            if let Ok(mut claiming) = state.claiming_handoff.lock() {
                *claiming = None;
            }
            if let Ok(mut active) = state.active_handoff.lock() {
                *active = Some(plan.handoff_id.clone());
            }
            state.disk_space_probe.cancel_in_flight();
            let _ = item.hide();
            let weak = item.as_weak();
            let offer_state = state.clone();
            thread::spawn(move || {
                let result = CoreIpcClient::connect().and_then(|mut client| {
                    let events = client.command(CoreCommand::AcceptHandoff {
                        handoff_id: plan.handoff_id.clone(),
                        filename: plan.filename.clone(),
                        download_dir: plan.download_dir.clone(),
                        allow_duplicate: false,
                        trusted_ui: true,
                        start_paused: false,
                        queue_id: plan.queue_id.clone(),
                        spec_override: None,
                    })?;
                    for envelope in &events {
                        update_known_tasks(
                            &offer_state.known_tasks,
                            envelope.sequence,
                            &envelope.event,
                        );
                    }
                    if events
                        .iter()
                        .any(|e| matches!(e.event, CoreEvent::DuplicateOffered { .. }))
                    {
                        return Err("duplicate task detected".into());
                    }
                    core_feedback::command_result(events)
                });
                match result {
                    Ok(()) => {
                        if !plan.download_dir.is_empty() {
                            if let Ok(mut settings) = offer_state.presenter_settings.lock() {
                                settings.record_recent_dir(&plan.download_dir);
                            }
                        }
                    }
                    Err(error) => {
                        trace(&format!(
                            "quick download failed for {}: {error}; falling back to confirm window",
                            plan.handoff_id
                        ));
                        if let Ok(mut failed) = offer_state.quick_failed.lock() {
                            failed.insert(plan.handoff_id.clone());
                        }
                        if let Ok(mut active) = offer_state.active_handoff.lock() {
                            if active.as_deref() == Some(plan.handoff_id.as_str()) {
                                *active = None;
                            }
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            show_next_offer(&weak, &offer_state);
                        });
                    }
                }
            });
            return;
        }
    }
    if let Ok(mut claiming) = state.claiming_handoff.lock() {
        *claiming = Some(offer.handoff_id.clone());
    }
    if state
        .offer_worker
        .send(OfferPresentJob::Claim {
            handoff_id: offer.handoff_id,
        })
        .is_err()
    {
        if let Ok(mut claiming) = state.claiming_handoff.lock() {
            *claiming = None;
        }
    }
}

pub(crate) fn apply_offer_present_outcome(
    window: &slint::Weak<ConfirmWindow>,
    state: &EventLoopState,
    outcome: OfferPresentOutcome,
) {
    match outcome {
        OfferPresentOutcome::ClaimFailed {
            handoff_id,
            restored,
        } => {
            if let Ok(mut claiming) = state.claiming_handoff.lock() {
                if claiming.as_deref() == Some(handoff_id.as_str()) {
                    *claiming = None;
                }
            }
            let still_front = state
                .pending
                .lock()
                .map(|items| {
                    items
                        .front()
                        .is_some_and(|front| front.handoff_id == handoff_id)
                })
                .unwrap_or(false);
            if !still_front {
                return;
            }
            if let Some((restored_pending, restored_variants)) = restored {
                if let Ok(mut items) = state.pending.lock() {
                    *items = restored_pending;
                }
                if let Ok(mut variants) = state.known_task_variants.lock() {
                    *variants = restored_variants;
                }
            }
            let next_front_differs = state
                .pending
                .lock()
                .ok()
                .and_then(|items| items.front().map(|front| front.handoff_id != handoff_id))
                .unwrap_or(false);
            if let Ok(mut active) = state.active_handoff.lock() {
                if active.is_none() || active.as_deref() == Some(handoff_id.as_str()) {
                    *active = None;
                }
            }
            if let Some(item) = window.upgrade() {
                let _ = item.hide();
            }
            if next_front_differs {
                show_next_offer(window, state);
            }
        }
        OfferPresentOutcome::Claimed { handoff_id } => {
            if let Ok(mut claiming) = state.claiming_handoff.lock() {
                if claiming.as_deref() == Some(handoff_id.as_str()) {
                    *claiming = None;
                }
            }
            let Some(item) = window.upgrade() else {
                return;
            };
            let Some(offer) = state
                .pending
                .lock()
                .ok()
                .and_then(|items| items.front().cloned())
                .filter(|front| front.handoff_id == handoff_id)
            else {
                show_next_offer(window, state);
                return;
            };
            if state
                .active_handoff
                .lock()
                .map(|active| active.as_deref() == Some(handoff_id.as_str()))
                .unwrap_or(false)
            {
                return;
            }
            present_claimed_offer(&item, state, &offer);
        }
        OfferPresentOutcome::ReportFallback { handoff_id } => {
            let Some(item) = window.upgrade() else {
                return;
            };
            let mut removed = false;
            if let Ok(mut items) = state.pending.lock() {
                let before = items.len();
                items.retain(|entry| entry.handoff_id != handoff_id);
                removed = items.len() != before;
            }
            if removed {
                item.invoke_open_workbench(true, "".into());
                show_next_offer(window, state);
            }
        }
    }
}

pub(crate) fn present_claimed_offer(
    item: &ConfirmWindow,
    state: &EventLoopState,
    offer: &ResourceOffer,
) {
    trace(&format!("showing handoff {}", offer.handoff_id));
    let settings_snapshot = state
        .presenter_settings
        .lock()
        .map(|settings| settings.clone())
        .unwrap_or_default();
    let variants_snapshot = state
        .known_task_variants
        .lock()
        .map(|variants| variants.clone())
        .unwrap_or_default();
    let tasks_snapshot = state
        .known_tasks
        .lock()
        .map(|tasks| tasks.tasks().to_vec())
        .unwrap_or_default();
    let filename = if offer.filename.trim().is_empty() {
        filename_from_url(&offer.url)
    } else {
        offer.filename.clone()
    };
    let category = download_category(&filename, "", offer.resource_kind);
    let download_dir = settings_snapshot.directory_for(category);
    let (duplicate_text, duplicate_task_id) = find_duplicate_match_with_remux(
        &tasks_snapshot,
        &variants_snapshot,
        offer,
        &download_dir,
        &filename,
        settings_snapshot.hls_remux_ts_to_mp4,
    )
    .map(format_duplicate_notice)
    .unwrap_or_default();
    state
        .confirm_dir_overridden
        .store(false, std::sync::atomic::Ordering::Relaxed);
    item.set_live_recording(offer.resource_kind == ResourceKind::Live);
    item.set_is_local_payload(
        offer
            .local_source_path
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty()),
    );
    item.set_filename(filename.clone().into());
    item.set_download_dir(download_dir.clone().into());
    sync_confirm_save_preview(item);
    item.set_category(category.into());
    sync_confirm_selectors(
        item,
        &settings_snapshot,
        &download_dir,
        Some(hls_client::DEFAULT_QUEUE_ID),
    );
    item.set_url(safe_display_url(&offer.url).into());
    item.set_source_url(safe_display_url(&offer.source_page_url).into());
    item.set_source_host(url_host(&offer.source_page_url).into());
    item.set_download_host(url_host(&offer.url).into());
    item.set_resource_meta(format_resource_meta(offer, &filename).into());
    item.set_request_context(
        if offer.credential_ref.is_some() || offer.replay_context_ref.is_some() {
            "已安全继承网页凭据".into()
        } else if !offer.source_page_url.trim().is_empty() {
            "来自浏览器页面".into()
        } else {
            "直接下载链接".into()
        },
    );
    item.set_request_details(format_request_details(offer).into());
    item.set_duplicate_text(duplicate_text.into());
    item.set_duplicate_task_id(duplicate_task_id.into());
    item.set_details_expanded(false);
    item.set_remember_directory(false);
    item.set_suppress_site_kind(false);
    item.set_busy(false);
    item.set_busy_action("".into());
    clear_confirm_issue(item);
    state.disk_space_probe.request(item, offer.size, true);
    let remaining = state
        .pending
        .lock()
        .map(|items| items.len().saturating_sub(1))
        .unwrap_or_default();
    item.set_remaining(if remaining > 0 {
        format!("后面还有 {remaining} 个").into()
    } else {
        "".into()
    });
    if !item.window().is_visible() {
        // 从隐藏到显示才播放进场（淡入 + 升起）；队列里的下一条直接换内容。
        item.invoke_enter();
    }
    let quiet_fullscreen = native_window::is_foreground_fullscreen_or_busy();
    let shown = if quiet_fullscreen {
        native_window::show_non_activating(item, false, true).is_ok()
    } else {
        native_window::set_cloaked(item.window(), true);
        native_window::set_no_activate(item.window(), false);
        item.show().is_ok()
    };
    if shown {
        if let Ok(mut active) = state.active_handoff.lock() {
            *active = Some(offer.handoff_id.clone());
        }
        if quiet_fullscreen {
            fit_confirm_window(item);
        } else {
            fit_confirm_window(item);
            native_window::prepare_dialog(item, false, true, None);
        }
    } else {
        native_window::set_cloaked(item.window(), false);
        if let Ok(mut active) = state.active_handoff.lock() {
            *active = None;
        }
    }
    let _ = state.offer_worker.send(OfferPresentJob::Report {
        handoff_id: offer.handoff_id.clone(),
        shown,
    });
}
