//! Settings runtime.

use crate::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresenterRuntimeSettings {
    pub(crate) show_progress: bool,
    pub(crate) show_complete: bool,
    pub(crate) open_folder_on_complete: bool,
    pub(crate) sound_enabled: bool,
    pub(crate) dark: bool,
    pub(crate) theme_mode: theme::ThemeMode,
    pub(crate) reduce_motion: bool,
    pub(crate) workbench_visible: bool,
}

impl PresenterRuntimeSettings {
    pub(crate) fn from_response(response: Option<&CorePipeResponse>) -> Self {
        match response {
            Some(CorePipeResponse::Settings {
                progress_window_enabled,
                complete_popup_enabled,
                open_folder_on_complete,
                completion_sound_enabled,
                reduce_motion,
                ..
            }) => Self {
                show_progress: *progress_window_enabled,
                show_complete: *complete_popup_enabled,
                open_folder_on_complete: *open_folder_on_complete,
                sound_enabled: *completion_sound_enabled,
                dark: theme::ThemeMode::from_response(response).is_dark(),
                theme_mode: theme::ThemeMode::from_response(response),
                reduce_motion: *reduce_motion || os_reduce_motion(),
                workbench_visible: false,
            },
            _ => Self {
                dark: theme::ThemeMode::System.is_dark(),
                reduce_motion: os_reduce_motion(),
                ..Self::default()
            },
        }
    }
}

pub(crate) fn apply_runtime_settings(
    confirm: &ConfirmWindow,
    progress: &ProgressWindow,
    complete: &CompleteWindow,
    settings: PresenterRuntimeSettings,
) {
    native_window::apply_appearance(confirm, settings.dark, settings.reduce_motion);
    native_window::apply_appearance(progress, settings.dark, settings.reduce_motion);
    native_window::apply_appearance(complete, settings.dark, settings.reduce_motion);
}

/// Speed limit on/off toggle behind the workbench status-bar pill.
pub(crate) fn toggle_hud_speed_limit(
    current_enabled: bool,
    current_kib: u64,
) -> (
    bool,
    u64,
    std::collections::BTreeMap<String, serde_json::Value>,
) {
    let next_enabled = !(current_enabled && current_kib > 0);
    let mut values = std::collections::BTreeMap::new();
    values.insert(
        "download_speed_limit_enabled".into(),
        serde_json::Value::Bool(next_enabled),
    );
    let effective_kib = if next_enabled && current_kib == 0 {
        values.insert(
            "download_speed_limit_kib".into(),
            serde_json::Value::from(1024u64),
        );
        1024
    } else {
        current_kib
    };
    (next_enabled, effective_kib, values)
}

pub(crate) fn runtime_settings_for_workbench(
    base: PresenterRuntimeSettings,
    workbench: Option<&Rc<workbench::Workbench>>,
) -> PresenterRuntimeSettings {
    PresenterRuntimeSettings {
        workbench_visible: workbench.is_some_and(|w| w.window.window().is_visible()),
        ..base
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resync_progress_hud(
    progress: &slint::Weak<ProgressWindow>,
    runtime_settings: PresenterRuntimeSettings,
    workbench: Option<&Rc<workbench::Workbench>>,
    tasks: &[TaskSnapshot],
    fallback_dir: &str,
    active_hud: &Mutex<ActiveTaskHud>,
    rendered_hud_task: &Mutex<Option<String>>,
    hud_action_gen: &std::sync::atomic::AtomicU64,
    progress_user_moved: Option<&Arc<std::sync::atomic::AtomicBool>>,
) {
    let (primary, position, processing_elapsed) = active_hud
        .lock()
        .map(|mut hud| {
            let primary = hud.reconcile(tasks);
            let pos = hud.task_position();
            let elapsed = primary.as_ref().and_then(|task| {
                hud.processing_elapsed_secs(&task.task_id, std::time::Instant::now())
            });
            (primary, pos, elapsed)
        })
        .unwrap_or((None, (0, 0), None));
    match primary {
        Some(primary) => {
            reset_progress_action_for_new_task(
                progress,
                rendered_hud_task,
                hud_action_gen,
                &primary.task_id,
            );
            render_progress_hud(
                progress,
                runtime_settings_for_workbench(runtime_settings, workbench),
                &primary,
                position,
                fallback_dir,
                processing_elapsed,
                progress_user_moved,
            );
        }
        None => {
            clear_progress_hud_task_state(rendered_hud_task, hud_action_gen);
            if let Some(item) = progress.upgrade() {
                item.set_action_busy(false);
                item.set_action_error(false);
                item.set_action_text("".into());
                let _ = item.hide();
            }
        }
    }
}

pub(crate) fn handle_settings_response(
    response: &CorePipeResponse,
    presenter_settings: &Mutex<PresenterSettings>,
    runtime_settings: &RefCell<PresenterRuntimeSettings>,
) -> Option<PresenterRuntimeSettings> {
    presenter_settings.lock().ok().and_then(|mut settings| {
        update_presenter_settings(response, &mut settings, &mut runtime_settings.borrow_mut())
    })
}
