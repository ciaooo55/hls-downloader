//! Settings.

use crate::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PresenterSettings {
    pub(crate) download_dir: String,
    pub(crate) category_media: String,
    pub(crate) category_program: String,
    pub(crate) category_archive: String,
    pub(crate) category_other: String,
    pub(crate) queue_profiles: Vec<hls_client::QueueProfile>,
    pub(crate) recent_dirs: Vec<String>,
    pub(crate) speed_limit_kib: u64,
    pub(crate) speed_limit_enabled: bool,
    pub(crate) quick_download_enabled: bool,
    pub(crate) hls_remux_ts_to_mp4: bool,
    pub(crate) completion_power_action: String,
}

/// 任务自身没有保存目录时使用的默认下载目录。
pub(crate) fn fallback_download_dir(settings: &Mutex<PresenterSettings>) -> String {
    settings
        .lock()
        .map(|settings| settings.download_dir.clone())
        .unwrap_or_default()
}

impl Default for PresenterSettings {
    fn default() -> Self {
        Self {
            download_dir: String::new(),
            category_media: String::new(),
            category_program: String::new(),
            category_archive: String::new(),
            category_other: String::new(),
            queue_profiles: Vec::new(),
            recent_dirs: Vec::new(),
            speed_limit_kib: 0,
            speed_limit_enabled: false,
            quick_download_enabled: false,
            hls_remux_ts_to_mp4: true,
            completion_power_action: String::new(),
        }
    }
}

pub(crate) fn normalized_dir_key(path: &str) -> String {
    let trimmed = path.trim();
    let stripped = trimmed.trim_end_matches(['\\', '/']);
    if stripped.is_empty() {
        trimmed.to_ascii_lowercase()
    } else {
        stripped.to_ascii_lowercase()
    }
}

pub(crate) struct SettingsReload<C> {
    pub(crate) client: Option<C>,
    pub(crate) last_request: std::time::Instant,
}

impl<C> SettingsReload<C> {
    pub(crate) fn reload(
        &mut self,
        now: std::time::Instant,
        mut connect: impl FnMut() -> Result<C, String>,
        mut load: impl FnMut(&mut C) -> Result<CorePipeResponse, String>,
    ) -> Option<CorePipeResponse> {
        if now.saturating_duration_since(self.last_request) >= Duration::from_secs(60) {
            self.client = None;
        }
        self.last_request = now;
        // Settings reads are safe to retry once if an idle/broken pipe fails.
        for _ in 0..2 {
            if self.client.is_none() {
                self.client = connect().ok();
            }
            let Some(client) = self.client.as_mut() else {
                continue;
            };
            match load(client) {
                Ok(response) => {
                    return matches!(response, CorePipeResponse::Settings { .. })
                        .then_some(response);
                }
                Err(_) => self.client = None,
            }
        }
        None
    }
}

pub(crate) fn update_presenter_settings(
    response: &CorePipeResponse,
    presenter: &mut PresenterSettings,
    runtime: &mut PresenterRuntimeSettings,
) -> Option<PresenterRuntimeSettings> {
    if !matches!(response, CorePipeResponse::Settings { .. }) {
        return None;
    }
    let previous_recent = std::mem::take(&mut presenter.recent_dirs);
    *presenter = PresenterSettings::from_response(Some(response));
    presenter.recent_dirs = previous_recent;
    *runtime = PresenterRuntimeSettings::from_response(Some(response));
    Some(*runtime)
}

pub(crate) fn presenter_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or_default();
        format!("presenter-{}-{started}", std::process::id())
    })
}

impl PresenterSettings {
    pub(crate) fn from_response(response: Option<&CorePipeResponse>) -> Self {
        let Some(CorePipeResponse::Settings {
            download_dir,
            category_dir_media,
            category_dir_program,
            category_dir_archive,
            category_dir_other,
            queue_profiles,
            speed_limit_kib,
            speed_limit_enabled,
            quick_download_enabled,
            hls_remux_ts_to_mp4,
            completion_power_action,
            ..
        }) = response
        else {
            return Self {
                queue_profiles: queue_editor::ordered_profiles(&[]),
                ..Self::default()
            };
        };
        Self {
            download_dir: download_dir.clone(),
            category_media: category_dir_media.clone(),
            category_program: category_dir_program.clone(),
            category_archive: category_dir_archive.clone(),
            category_other: category_dir_other.clone(),
            queue_profiles: queue_editor::ordered_profiles(queue_profiles),
            recent_dirs: Vec::new(),
            speed_limit_kib: *speed_limit_kib,
            speed_limit_enabled: *speed_limit_enabled,
            quick_download_enabled: *quick_download_enabled,
            hls_remux_ts_to_mp4: *hls_remux_ts_to_mp4,
            completion_power_action: completion_power_action.clone(),
        }
    }

    pub(crate) fn ordered_queues(&self) -> Vec<hls_client::QueueProfile> {
        queue_editor::ordered_profiles(&self.queue_profiles)
    }

    pub(crate) fn queue_names(&self) -> Vec<slint::SharedString> {
        queue_editor::queue_option_names(&self.ordered_queues())
    }

    pub(crate) fn queue_index_for_id(&self, queue_id: &str) -> i32 {
        queue_editor::queue_index_for_id(&self.ordered_queues(), queue_id)
    }

    pub(crate) fn queue_id_at(&self, index: i32) -> String {
        queue_editor::queue_id_at(&self.ordered_queues(), index)
    }

    pub(crate) fn record_recent_dir(&mut self, directory: &str) {
        let trimmed = directory.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = normalized_dir_key(trimmed);
        self.recent_dirs
            .retain(|entry| normalized_dir_key(entry) != key);
        self.recent_dirs.insert(0, trimmed.to_owned());
        self.recent_dirs.truncate(8);
    }

    pub(crate) fn recent_dirs_for(&self, current: &str) -> (Vec<String>, i32) {
        let mut dirs = Vec::new();
        let mut keys = HashSet::new();
        let mut push = |candidate: &str| {
            let trimmed = candidate.trim();
            if trimmed.is_empty() || dirs.len() >= 12 {
                return;
            }
            let key = normalized_dir_key(trimmed);
            if keys.insert(key) {
                dirs.push(trimmed.to_owned());
            }
        };
        for recent in &self.recent_dirs {
            push(recent);
        }
        push(&self.download_dir);
        push(&self.category_media);
        push(&self.category_program);
        push(&self.category_archive);
        push(&self.category_other);
        push(current);
        let current_key = normalized_dir_key(current);
        let index = if current_key.is_empty() {
            -1
        } else {
            dirs.iter()
                .position(|entry| normalized_dir_key(entry) == current_key)
                .map_or(-1, |idx| idx as i32)
        };
        (dirs, index)
    }

    pub(crate) fn directory_for(&self, category: &str) -> String {
        let configured = match category {
            "media" => &self.category_media,
            "program" => &self.category_program,
            "archive" => &self.category_archive,
            _ => &self.category_other,
        };
        if configured.trim().is_empty() {
            self.download_dir.clone()
        } else {
            configured.clone()
        }
    }

    pub(crate) fn remember(&mut self, category: &str, directory: String) {
        match category {
            "media" => self.category_media = directory,
            "program" => self.category_program = directory,
            "archive" => self.category_archive = directory,
            _ => self.category_other = directory,
        }
    }

    pub(crate) fn category_dirs_json(&self) -> String {
        serde_json::json!({
            "media": self.category_media,
            "program": self.category_program,
            "archive": self.category_archive,
            "other": self.category_other,
        })
        .to_string()
    }
}
