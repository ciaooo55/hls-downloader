//! Confirmation.

use crate::*;

const CONFIRM_WIDTH: f32 = 520.0;

pub(crate) fn confirm_window_logical_size_for(
    work_area: (u32, u32),
    scale_factor: f32,
    target_height: f32,
) -> Option<(f32, f32)> {
    if work_area.0 == 0 || work_area.1 == 0 || !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    Some((
        (work_area.0 as f32 / scale_factor).min(CONFIRM_WIDTH),
        (work_area.1 as f32 / scale_factor).min(target_height),
    ))
}

pub(crate) fn format_save_preview(download_dir: &str, filename: &str) -> String {
    let dir = download_dir.trim();
    if dir.is_empty() {
        return filename.to_owned();
    }
    let trimmed = dir.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        format!("\\{filename}")
    } else {
        format!("{trimmed}\\{filename}")
    }
}

pub(crate) fn sync_confirm_save_preview(item: &ConfirmWindow) {
    let preview = format_save_preview(&item.get_download_dir(), &item.get_filename());
    item.set_save_preview(preview.into());
}

pub(crate) fn toggle_confirm_details(item: &ConfirmWindow) {
    if item.get_busy() {
        return;
    }
    item.set_details_expanded(!item.get_details_expanded());
    let window = item.window();
    let width = window.size().to_logical(window.scale_factor()).width;
    item.set_expansion_lift(resize_popup(
        window,
        width,
        item.get_dialog_height(),
        item.get_expansion_lift(),
    ));
}

// 仅在真实确认或 fixture 的 show() 成功后调用；离屏预热不参与尺寸适配。
pub(crate) fn fit_confirm_window(confirm: &ConfirmWindow) {
    let continuing = confirm.get_continuing_queue();
    confirm.set_continuing_queue(false);
    if !continuing {
        confirm.set_expansion_lift(0);
    }
    #[cfg(windows)]
    {
        let weak = confirm.as_weak();
        // show() 和首个计时器都可能早于 HWND 创建，等待 Winit 的实际创建通知。
        let _ = slint::spawn_local(async move {
            let Some(confirm) = weak.upgrade() else {
                return;
            };
            use slint::winit_030::{
                winit::{
                    dpi::{PhysicalPosition, PhysicalSize},
                    raw_window_handle::{HasWindowHandle, RawWindowHandle},
                },
                WinitWindowAccessor,
            };
            let native = match confirm.window().winit_window().await {
                Ok(native) => native,
                Err(error) => {
                    trace(&format!("fit confirm: {error}"));
                    return;
                }
            };
            if !confirm.window().is_visible() {
                return;
            }
            // Winit 会保留隐藏前的位置。沿用展开/收起时的工作区限制和上移补偿。
            if continuing {
                confirm.set_expansion_lift(resize_popup(
                    confirm.window(),
                    CONFIRM_WIDTH,
                    confirm.get_dialog_height(),
                    confirm.get_expansion_lift(),
                ));
                return;
            }
            let Ok(handle) = native.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return;
            };
            let Some((work_left, work_top, work_right, work_bottom)) =
                native_window::work_area(Some(handle.hwnd.get() as i64))
            else {
                trace(&format!(
                    "fit confirm: monitor query failed {}",
                    std::io::Error::last_os_error()
                ));
                return;
            };
            let work_width = (work_right - work_left) as u32;
            let work_height = (work_bottom - work_top) as u32;
            let scale = native.scale_factor() as f32;
            let Some((width, height)) = confirm_window_logical_size_for(
                (work_width, work_height),
                scale,
                confirm.get_dialog_height(),
            ) else {
                return;
            };
            let width = (width * scale).round() as u32;
            let height = (height * scale).round() as u32;
            trace(&format!(
                "fit confirm work={work_width}x{work_height} scale={scale} size={width}x{height}"
            ));
            let _ = native.request_inner_size(PhysicalSize::new(width, height));
            native.set_outer_position(PhysicalPosition::new(
                work_left + ((work_width - width) / 2) as i32,
                work_top + ((work_height - height) / 2) as i32,
            ));
            round_native_window(confirm.window());
        });
    }
    #[cfg(not(windows))]
    let _ = confirm;
}

pub(crate) fn sync_confirm_selectors(
    item: &ConfirmWindow,
    settings: &PresenterSettings,
    current_dir: &str,
    preferred_queue_id: Option<&str>,
) {
    let queue_names = settings.queue_names();
    let queue_index = match preferred_queue_id {
        Some(queue_id) => settings.queue_index_for_id(queue_id),
        None => {
            let current = item.get_queue_index();
            if current >= 0 && (current as usize) < queue_names.len() {
                current
            } else {
                settings.queue_index_for_id(hls_client::DEFAULT_QUEUE_ID)
            }
        }
    };
    item.set_queue_names(slint::ModelRc::new(slint::VecModel::from(queue_names)));
    item.set_queue_index(queue_index);
    let recent_dirs = settings.recent_dirs_for(current_dir);
    item.set_recent_dirs(slint::ModelRc::new(slint::VecModel::from(
        recent_dirs
            .iter()
            .map(|dir| RecentFolder {
                path: dir.as_str().into(),
                label: recent_folder_label(dir, &recent_dirs).into(),
            })
            .collect::<Vec<_>>(),
    )));
    sync_recent_dir_index(item, current_dir);
}

pub(crate) fn sync_recent_dir_index(item: &ConfirmWindow, current: &str) {
    use slint::Model;
    let key = normalized_dir_key(current);
    let index = item
        .get_recent_dirs()
        .iter()
        .position(|folder| normalized_dir_key(&folder.path) == key);
    item.set_recent_dir_index(index.map_or(-1, |i| i as i32));
}

// 常用目录只显示能区分它们的最短尾部，完整路径仍用于选择、悬停和读屏。
fn recent_folder_label<'a>(dir: &'a str, dirs: &[String]) -> &'a str {
    let path = dir.trim_end_matches(['\\', '/']);
    let key = normalized_dir_key(dir);
    for (index, _) in path.rmatch_indices(['\\', '/']) {
        if !dirs
            .iter()
            .any(|other| other != dir && normalized_dir_key(other).ends_with(&key[index..]))
        {
            return &path[index + 1..];
        }
    }
    dir
}

pub(crate) fn refresh_confirm_target(item: &ConfirmWindow, state: &EventLoopState) {
    sync_confirm_save_preview(item);
    clear_confirm_issue(item);
    let Some(offer) = state
        .pending
        .lock()
        .ok()
        .and_then(|items| items.front().cloned())
    else {
        item.set_duplicate_text("".into());
        item.set_duplicate_task_id("".into());
        state.disk_space_probe.request(item, 0, false);
        return;
    };
    let hls_remux_ts_to_mp4 = state
        .presenter_settings
        .lock()
        .map(|settings| settings.hls_remux_ts_to_mp4)
        .unwrap_or(true);
    let download_dir = item.get_download_dir().to_string();
    let filename = item.get_filename().to_string();
    item.set_resource_meta(format_resource_meta(&offer, &filename).into());
    let (duplicate_text, duplicate_task_id) =
        confirm_duplicate_notice(state, &offer, &download_dir, &filename, hls_remux_ts_to_mp4);
    item.set_duplicate_text(duplicate_text.into());
    item.set_duplicate_task_id(duplicate_task_id.into());
    state.disk_space_probe.request(item, offer.size, false);
}

pub(crate) type ConfirmDiskSpaceJob = (u64, String, u64);
pub(crate) type ConfirmDiskSpaceSlot = (Mutex<Option<ConfirmDiskSpaceJob>>, std::sync::Condvar);

pub(crate) struct ConfirmDiskSpaceDropGuard {
    pub(crate) slot: Arc<ConfirmDiskSpaceSlot>,
    pub(crate) closed: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ConfirmDiskSpaceDropGuard {
    fn drop(&mut self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        let mut guard = match self.slot.0.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = None;
        drop(guard);
        self.slot.1.notify_all();
    }
}

#[derive(Clone)]
pub(crate) struct ConfirmDiskSpaceProbe {
    pub(crate) slot: Arc<ConfirmDiskSpaceSlot>,
    pub(crate) generation: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) last_dir: Arc<Mutex<String>>,
    pub(crate) _drop_guard: Arc<ConfirmDiskSpaceDropGuard>,
}

impl ConfirmDiskSpaceProbe {
    pub(crate) fn new_for_window(confirm: slint::Weak<ConfirmWindow>) -> Self {
        Self::spawn(
            target_check::query_available_space,
            move |generation_ref, gen, status| {
                let generation_for_ui = Arc::clone(generation_ref);
                confirm
                    .upgrade_in_event_loop(move |item| {
                        if generation_for_ui.load(std::sync::atomic::Ordering::Acquire) == gen {
                            apply_confirm_disk_space_status(&item, status);
                        }
                    })
                    .is_ok()
            },
        )
    }

    pub(crate) fn spawn(
        mut query_space: impl FnMut(&str) -> Option<u64> + Send + 'static,
        mut publish: impl FnMut(
                &Arc<std::sync::atomic::AtomicU64>,
                u64,
                Option<target_check::DiskSpaceStatus>,
            ) -> bool
            + Send
            + 'static,
    ) -> Self {
        let slot: Arc<ConfirmDiskSpaceSlot> =
            Arc::new((Mutex::new(None), std::sync::Condvar::new()));
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_guard = Arc::new(ConfirmDiskSpaceDropGuard {
            slot: Arc::clone(&slot),
            closed: Arc::clone(&closed),
        });
        let worker_slot = Arc::clone(&slot);
        let worker_gen = Arc::clone(&generation);
        let worker_closed = Arc::clone(&closed);
        thread::spawn(move || loop {
            let job = {
                let mut guard = match worker_slot.0.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                while guard.is_none() && !worker_closed.load(std::sync::atomic::Ordering::Acquire) {
                    guard = match worker_slot.1.wait(guard) {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                }
                if worker_closed.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                guard.take()
            };
            let Some((gen, dir, expected_size)) = job else {
                continue;
            };
            if worker_gen.load(std::sync::atomic::Ordering::Acquire) != gen {
                continue;
            }
            let status = query_space(&dir).map(|free_bytes| {
                target_check::format_disk_space_status(free_bytes, expected_size)
            });
            if worker_gen.load(std::sync::atomic::Ordering::Acquire) != gen {
                continue;
            }
            if !publish(&worker_gen, gen, status) {
                return;
            }
        });
        Self {
            slot,
            generation,
            last_dir: Arc::new(Mutex::new(String::new())),
            _drop_guard: drop_guard,
        }
    }

    #[cfg(test)]
    pub(crate) fn noop() -> Self {
        let slot: Arc<ConfirmDiskSpaceSlot> =
            Arc::new((Mutex::new(None), std::sync::Condvar::new()));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let drop_guard = Arc::new(ConfirmDiskSpaceDropGuard {
            slot: Arc::clone(&slot),
            closed,
        });
        Self {
            slot,
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_dir: Arc::new(Mutex::new(String::new())),
            _drop_guard: drop_guard,
        }
    }

    pub(crate) fn request(
        &self,
        item: &ConfirmWindow,
        expected_size: u64,
        force_clear: bool,
    ) -> u64 {
        let dir = item.get_download_dir().to_string();
        let dir_changed = match self.last_dir.lock() {
            Ok(mut previous) => {
                let changed = *previous != dir;
                if changed {
                    *previous = dir.clone();
                }
                changed
            }
            Err(poisoned) => {
                let mut previous = poisoned.into_inner();
                let changed = *previous != dir;
                *previous = dir.clone();
                changed
            }
        };
        if force_clear || dir_changed {
            apply_confirm_disk_space_status(item, None);
        }
        let gen = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        let mut guard = match self.slot.0.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some((gen, dir, expected_size));
        drop(guard);
        self.slot.1.notify_one();
        gen
    }

    pub(crate) fn cancel_in_flight(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let mut guard = match self.slot.0.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = None;
    }
}

pub(crate) fn apply_confirm_disk_space_status(
    item: &ConfirmWindow,
    status: Option<target_check::DiskSpaceStatus>,
) {
    match status {
        Some(status) => {
            item.set_free_space_hint(status.hint.into());
            item.set_free_space_low(status.low_space);
        }
        None => {
            item.set_free_space_hint("".into());
            item.set_free_space_low(false);
        }
    }
}

pub(crate) fn sync_confirm_filename_category(
    item: &ConfirmWindow,
    settings: &PresenterSettings,
    resource_kind: ResourceKind,
    dir_overridden: bool,
) {
    // 手动选分类后改名不能把该目录记到另一分类。仅改目录仍允许按文件名分类。
    if item.get_category_overridden() {
        return;
    }
    let filename = item.get_filename().to_string();
    let next_category = download_category(&filename, "", resource_kind);
    if item.get_category().as_str() != next_category {
        item.set_category(next_category.into());
    }
    if !dir_overridden {
        let next_dir = settings.directory_for(next_category);
        if item.get_download_dir().as_str() != next_dir {
            item.set_download_dir(next_dir.clone().into());
            sync_confirm_selectors(item, settings, &next_dir, None);
        }
    }
}

#[allow(clippy::type_complexity)]
pub(crate) fn take_offer_for_workbench_editor(
    item: &ConfirmWindow,
    pending: &Mutex<VecDeque<ResourceOffer>>,
    active_handoff: &Mutex<Option<String>>,
    presenter_settings: &Mutex<PresenterSettings>,
) -> Option<Option<(ResourceOffer, String, String, String)>> {
    let offer = pending.lock().ok().and_then(|items| items.front().cloned());
    if item.get_is_local_payload()
        || offer
            .as_ref()
            .is_some_and(|entry| entry.local_source_path.is_some())
    {
        return None;
    }
    let Some(offer) = offer else {
        return Some(None);
    };
    let filename = item.get_filename().to_string();
    let download_dir = item.get_download_dir().trim().to_string();
    let queue_id = presenter_settings
        .lock()
        .map(|settings| settings.queue_id_at(item.get_queue_index()))
        .unwrap_or_else(|_| hls_client::DEFAULT_QUEUE_ID.to_string());
    if let Ok(mut items) = pending.lock() {
        if offer.handoff_id.is_empty() {
            let _ = items.pop_front();
        } else {
            items.retain(|entry| entry.handoff_id != offer.handoff_id);
        }
    }
    if let Ok(mut active) = active_handoff.lock() {
        if active.as_deref() == Some(offer.handoff_id.as_str()) {
            *active = None;
        }
    }
    Some(Some((offer, filename, download_dir, queue_id)))
}

pub(crate) fn confirmed_filename(input: &str) -> Result<&str, target_check::TargetIssue> {
    // Show the existing repair action for trailing spaces and control characters.
    target_check::check_name(input)?;
    let name = input.trim();
    target_check::check_name(name)?;
    Ok(name)
}

pub(crate) fn set_confirm_issue(item: &ConfirmWindow, text: &str, actions: [(&str, &str); 2]) {
    if !text.is_empty() {
        item.invoke_reset_scroll();
    }
    item.set_error_text(text.into());
    item.set_error_primary_label(actions[0].0.into());
    item.set_error_primary_command(actions[0].1.into());
    item.set_error_secondary_label(actions[1].0.into());
    item.set_error_secondary_command(actions[1].1.into());
}

pub(crate) fn clear_confirm_issue(item: &ConfirmWindow) {
    set_confirm_issue(item, "", [("", ""), ("", "")]);
}
