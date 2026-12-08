use crate::{SettingField, SettingsWindow};
use hls_client::CorePipeResponse;
use serde_json::Value;
use slint::{Model, ModelRc, VecModel};
use std::collections::BTreeMap;

/// Settings pages. `ui/settings.slint` uses the label itself as the page identifier
/// (`selected-group`, `group-selected(string)`); `label`/`from_label` are the only
/// place that string maps back to a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsGroup {
    General,
    Download,
    Schedule,
    Browser,
    Media,
    Advanced,
}

impl SettingsGroup {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Download,
        Self::Schedule,
        Self::Browser,
        Self::Media,
        Self::Advanced,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "通用",
            Self::Download => "下载",
            Self::Schedule => "计划",
            Self::Browser => "浏览器",
            Self::Media => "媒体",
            Self::Advanced => "高级",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|group| group.label() == label)
    }
}

use SettingsGroup::{Advanced, Browser, Download, General, Media, Schedule};

/// One row on a settings page: the Core setting it edits, the card (section) it sits in,
/// its name, and a one-line explanation shown under the name (units, what 0 or empty means).
struct FieldSpec {
    group: SettingsGroup,
    section: &'static str,
    key: &'static str,
    label: &'static str,
    hint: &'static str,
}

const fn field(
    group: SettingsGroup,
    section: &'static str,
    key: &'static str,
    label: &'static str,
    hint: &'static str,
) -> FieldSpec {
    FieldSpec {
        group,
        section,
        key,
        label,
        hint,
    }
}

// Each entry names an existing Core setting; order is display order. Saving sends only
// edited keys so settings changed by the browser or another UI window are preserved.
// Not listed on purpose: `task_sort` (set by the workbench column headers) and
// `preferred_cast_device_id` (remembered from the last cast device).
const FIELDS: &[FieldSpec] = &[
    field(General, "启动", "start_on_login", "登录 Windows 时启动", ""),
    field(
        General,
        "启动",
        "resume_interrupted",
        "启动时继续未完成的任务",
        "",
    ),
    field(
        General,
        "启动",
        "clipboard_watch",
        "监视剪贴板",
        "复制下载链接时提示新建任务",
    ),
    field(
        General,
        "通知",
        "progress_window_enabled",
        "显示下载进度浮窗",
        "主窗口未打开时显示在屏幕右下角",
    ),
    field(
        General,
        "通知",
        "complete_popup_enabled",
        "下载完成时通知",
        "",
    ),
    field(
        General,
        "通知",
        "open_folder_on_complete",
        "完成后打开保存位置",
        "每个任务完成后自动打开所在文件夹",
    ),
    field(
        General,
        "通知",
        "completion_sound_enabled",
        "完成提示音",
        "",
    ),
    field(General, "外观", "theme_mode", "主题", ""),
    field(
        General,
        "外观",
        "reduce_motion",
        "减少动态效果",
        "关闭窗口和列表的过渡动画",
    ),
    field(Download, "保存位置", "download_dir", "默认保存位置", ""),
    field(
        Download,
        "保存位置",
        "auto_category",
        "按类型分开保存",
        "媒体、程序、压缩包和其他文件分别存到下面的文件夹",
    ),
    field(Download, "保存位置", "category_dir_media", "媒体", ""),
    field(Download, "保存位置", "category_dir_program", "程序", ""),
    field(Download, "保存位置", "category_dir_archive", "压缩包", ""),
    field(Download, "保存位置", "category_dir_other", "其他", ""),
    field(
        Download,
        "保存位置",
        "temp_dir",
        "临时文件位置",
        "下载中的分片与合并过程文件",
    ),
    field(
        Download,
        "连接",
        "default_concurrency",
        "每个任务的连接数",
        "",
    ),
    field(Download, "连接", "queue_max", "同时下载的任务数", ""),
    field(
        Download,
        "连接",
        "auto_retry_max",
        "失败后自动重试次数",
        "0 表示不自动重试",
    ),
    field(
        Download,
        "速度",
        "speed_limit_enabled",
        "限制下载速度",
        "主窗口状态栏也可以一键开关",
    ),
    field(
        Download,
        "速度",
        "speed_limit_kib",
        "速度上限",
        "单位 KiB/s，作用于全部任务",
    ),
    field(
        Download,
        "速度",
        "hourly_quota_mib",
        "每小时流量上限",
        "单位 MiB，按最近 60 分钟统计；0 表示不限制",
    ),
    field(Download, "文件", "existing_file_policy", "遇到同名文件", ""),
    field(
        Download,
        "文件",
        "allow_duplicate",
        "允许重复添加同一地址",
        "",
    ),
    field(
        Download,
        "文件",
        "keep_temp_files",
        "保留过程文件",
        "完成后不删除分片和临时文件，便于排查问题",
    ),
    field(
        Schedule,
        "定时限速",
        "schedule_enabled",
        "按时段限速",
        "时段内改用下面的速度上限",
    ),
    field(
        Schedule,
        "定时限速",
        "schedule_start",
        "开始时间",
        "24 小时制，例如 09:00",
    ),
    field(
        Schedule,
        "定时限速",
        "schedule_end",
        "结束时间",
        "24 小时制，例如 18:00",
    ),
    field(
        Schedule,
        "定时限速",
        "schedule_kib",
        "时段内速度上限",
        "单位 KiB/s",
    ),
    field(
        Schedule,
        "队列",
        "queue_auto_start_enabled",
        "定时开始下载队列",
        "",
    ),
    field(
        Schedule,
        "队列",
        "queue_auto_start_time",
        "开始时间",
        "24 小时制，例如 02:00",
    ),
    field(
        Schedule,
        "队列",
        "queue_auto_stop_enabled",
        "定时停止下载队列",
        "",
    ),
    field(
        Schedule,
        "队列",
        "queue_auto_stop_time",
        "停止时间",
        "24 小时制，例如 07:00",
    ),
    field(
        Schedule,
        "队列",
        "queue_active_days",
        "生效日",
        "周一为 1、周日为 7，用逗号分隔，例如 1,2,3,4,5",
    ),
    field(
        Schedule,
        "完成后",
        "completion_power_action",
        "全部下载完成后",
        "单个队列可在队列管理里另设",
    ),
    field(
        Browser,
        "下载接管",
        "takeover_enabled",
        "接管浏览器下载",
        "",
    ),
    field(
        Browser,
        "下载接管",
        "takeover_minimum_bytes",
        "最小接管大小",
        "单位字节；更小的文件仍由浏览器下载",
    ),
    field(
        Browser,
        "下载接管",
        "quick_download_enabled",
        "接管后直接开始",
        "不弹出确认窗口",
    ),
    field(
        Media,
        "流媒体",
        "hls_remux_ts_to_mp4",
        "将 TS 封装为 MP4",
        "点播 HLS 无损转换，不重新编码",
    ),
    field(
        Media,
        "流媒体",
        "skip_ad_segments",
        "跳过已识别的广告分段",
        "",
    ),
    field(Media, "流媒体", "download_subtitles", "同时下载字幕", ""),
    field(
        Media,
        "流媒体",
        "live_record_max_minutes",
        "直播最长录制时长",
        "单位分钟，0 表示不限制",
    ),
    field(
        Media,
        "组件",
        "ffmpeg_path",
        "FFmpeg 位置",
        "留空使用随附的 FFmpeg",
    ),
    field(
        Media,
        "投屏",
        "tvbox_endpoint",
        "TVBox 接收地址",
        "仅使用 TVBox 时填写",
    ),
    field(Advanced, "网络代理", "proxy_mode", "代理", ""),
    field(
        Advanced,
        "网络代理",
        "proxy_url",
        "代理服务器",
        "例如 http://127.0.0.1:7890",
    ),
    field(
        Advanced,
        "网络代理",
        "proxy_bypass",
        "不使用代理的地址",
        "多个地址用逗号分隔",
    ),
    field(
        Advanced,
        "请求",
        "default_user_agent",
        "User-Agent",
        "留空使用内置值",
    ),
    field(Advanced, "请求", "default_referer", "Referer", "留空不发送"),
    field(Advanced, "请求", "default_origin", "Origin", "留空不发送"),
    field(
        Advanced,
        "请求",
        "allowed_hosts",
        "允许使用手动凭据的站点",
        "多个域名用逗号分隔；留空不限制",
    ),
    field(
        Advanced,
        "请求",
        "http_chunk_size_mb",
        "HTTP 分段大小",
        "单位 MiB",
    ),
    field(Advanced, "安全", "av_scan_enabled", "下载完成后扫描", ""),
    field(
        Advanced,
        "安全",
        "av_scan_command",
        "扫描命令",
        "留空使用 Windows Defender；自定义命令须包含 {file}",
    ),
    field(
        Advanced,
        "安全",
        "av_scan_fail_on_threat",
        "发现威胁时禁止打开",
        "",
    ),
];

// Choice settings keep Core values in storage and show product copy in the UI.
pub(crate) fn choice_options(key: &str) -> &'static [(&'static str, &'static str)] {
    match key {
        "theme_mode" => &[("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")],
        "proxy_mode" => &[
            ("direct", "直连"),
            ("system", "系统代理"),
            ("manual", "手动代理"),
        ],
        "existing_file_policy" => &[
            ("rename", "自动重命名"),
            ("overwrite", "覆盖已有文件"),
            ("skip", "跳过下载"),
        ],
        "completion_power_action" => &crate::presenter::POWER_ACTION_CHOICES,
        _ => &[],
    }
}

fn choice_label<'a>(key: &str, code: &'a str) -> &'a str {
    choice_options(key)
        .iter()
        .find(|(value, _)| *value == code)
        .map(|(_, label)| *label)
        .unwrap_or(code)
}

pub struct SettingsEditor {
    pub window: SettingsWindow,
    pub values: BTreeMap<String, Value>,
    pub dirty: BTreeMap<String, Value>,
    invalid: BTreeMap<String, (String, String)>,
    rules: Vec<crate::site_rules::SiteRuleDraft>,
    rules_error: Option<String>,
    rules_changed: bool,
}

fn settings_values(response: &CorePipeResponse) -> BTreeMap<String, Value> {
    // Core already strips proxy passwords from every settings response.
    serde_json::to_value(response)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

impl SettingsEditor {
    pub fn new(
        response: &CorePipeResponse,
        parent: &crate::WorkbenchWindow,
    ) -> Result<Self, slint::PlatformError> {
        let window = SettingsWindow::new()?;
        crate::native_window::inherit_appearance(&window, parent);
        window.set_groups(ModelRc::new(VecModel::from(
            SettingsGroup::ALL
                .iter()
                .map(|group| group.label().into())
                .collect::<Vec<_>>(),
        )));
        let values = settings_values(response);
        let parsed = crate::site_rules::SiteRuleDraft::parse(
            values
                .get("site_rules")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let (rules, rules_error) = match parsed {
            Ok(rules) => (rules, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let editor = Self {
            window,
            values,
            dirty: BTreeMap::new(),
            invalid: BTreeMap::new(),
            rules,
            rules_error,
            rules_changed: false,
        };
        editor.render_rules();
        editor.render(General);
        Ok(editor)
    }

    pub fn has_unsaved_changes(&self) -> bool {
        !self.dirty.is_empty() || self.rules_changed
    }

    pub fn has_validation_errors(&self) -> bool {
        !self.invalid.is_empty() || self.rules_error.is_some()
    }

    pub fn discard_unsaved_secrets(&mut self) {
        if self.dirty.remove("proxy_url").is_some() || self.invalid.remove("proxy_url").is_some() {
            self.render(self.selected_group());
        }
    }

    pub fn edit(&mut self, key: &str, text: &str) -> Result<(), String> {
        let original = self.values.get(key).ok_or("未知设置项")?;
        if let Err(error) = validate_setting_text(key, text) {
            self.dirty.remove(key);
            let draft = if key == "proxy_url" { "" } else { text };
            self.invalid
                .insert(key.into(), (draft.into(), error.clone()));
            if key == "proxy_url" {
                self.render(self.selected_group());
            }
            return Err(error);
        }
        // A choice field hands back the label it shows; `choice_options` is the one
        // table that maps it to the Core value.
        let options = choice_options(key);
        let text = if options.is_empty() {
            text
        } else {
            options
                .iter()
                .find(|(_, label)| *label == text)
                .map(|(code, _)| *code)
                .ok_or("未知选项")?
        };
        let value = match original {
            Value::Bool(_) => Value::Bool(text.parse().map_err(|_| "开关值无效")?),
            Value::Number(_) => {
                let number: u64 = match text.trim().parse() {
                    Ok(number) => number,
                    Err(_) => {
                        let error = "请输入有效的非负整数";
                        self.invalid.insert(key.into(), (text.into(), error.into()));
                        return Err(error.into());
                    }
                };
                Value::from(number)
            }
            _ => Value::String(text.to_owned()),
        };
        self.invalid.remove(key);
        if &value == original {
            self.dirty.remove(key);
        } else {
            self.dirty.insert(key.to_owned(), value.clone());
        }
        if !options.is_empty() {
            use slint::Model;
            let current_code = value.as_str().unwrap_or_default();
            let choice_index = options
                .iter()
                .position(|(code, _)| *code == current_code)
                .unwrap_or(0) as i32;
            let display_label = choice_label(key, current_code);
            let fields = self.window.get_fields();
            for row_idx in 0..fields.row_count() {
                if let Some(mut field) = fields.row_data(row_idx) {
                    if field.key.as_str() == key {
                        field.value = display_label.into();
                        field.choice_index = choice_index;
                        fields.set_row_data(row_idx, field);
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn build_field(&self, spec: &FieldSpec) -> Option<SettingField> {
        let key = spec.key;
        let value = self.dirty.get(key).or_else(|| self.values.get(key))?;
        let options = choice_options(key);
        let choices: Vec<&str> = options.iter().map(|(_, label)| *label).collect();
        let choice_index = if options.is_empty() {
            -1
        } else {
            let current = value.as_str().unwrap_or_default();
            options
                .iter()
                .position(|(code, _)| *code == current)
                .unwrap_or(0) as i32
        };
        let kind = if value.is_boolean() {
            "bool"
        } else if value.is_number() {
            "number"
        } else if !choices.is_empty() {
            "choice"
        } else if key.ends_with("_dir") || key.starts_with("category_dir_") {
            "directory"
        } else {
            "text"
        };
        Some(SettingField {
            section: spec.section.into(),
            hint: spec.hint.into(),
            key: key.into(),
            label: spec.label.into(),
            value: self
                .invalid
                .get(key)
                .map(|(draft, _)| draft.clone())
                .unwrap_or_else(|| {
                    value
                        .as_str()
                        .map(|code| choice_label(key, code).to_owned())
                        .unwrap_or_else(|| value.to_string())
                })
                .into(),
            checked: value.as_bool().unwrap_or(false),
            kind: kind.into(),
            choices: ModelRc::new(VecModel::from(
                choices
                    .iter()
                    .map(|choice| (*choice).into())
                    .collect::<Vec<_>>(),
            )),
            choice_index,
        })
    }

    /// The page Slint currently shows.
    pub fn selected_group(&self) -> SettingsGroup {
        SettingsGroup::from_label(&self.window.get_selected_group()).unwrap_or(General)
    }

    pub fn render(&self, group: SettingsGroup) {
        if self.window.get_selected_group().as_str() != group.label() {
            self.window.set_selected_group(group.label().into());
        }
        let fields = FIELDS
            .iter()
            .filter(|spec| spec.group == group)
            .filter_map(|spec| self.build_field(spec))
            .collect::<Vec<_>>();
        self.window.set_fields(ModelRc::new(VecModel::from(fields)));
    }

    fn sync_clean_fields(&self, group: SettingsGroup) {
        let expected: Vec<&FieldSpec> = FIELDS
            .iter()
            .filter(|spec| spec.group == group)
            .filter(|spec| self.dirty.contains_key(spec.key) || self.values.contains_key(spec.key))
            .collect();
        let fields = self.window.get_fields();
        let layout_matches = fields.row_count() == expected.len()
            && (0..expected.len()).all(|idx| {
                fields
                    .row_data(idx)
                    .is_some_and(|row| row.key.as_str() == expected[idx].key)
            });
        if !layout_matches {
            self.render(group);
            return;
        }
        for (idx, spec) in expected.into_iter().enumerate() {
            if self.dirty.contains_key(spec.key) || self.invalid.contains_key(spec.key) {
                continue;
            }
            if let Some(updated) = self.build_field(spec) {
                let changed = fields.row_data(idx).is_none_or(|current| {
                    current.value != updated.value
                        || current.checked != updated.checked
                        || current.choice_index != updated.choice_index
                        || current.kind != updated.kind
                });
                if changed {
                    fields.set_row_data(idx, updated);
                }
            }
        }
    }

    fn render_rules(&self) {
        self.window.set_site_rules(ModelRc::new(VecModel::from(
            self.rules
                .iter()
                .map(|rule| rule.row.clone())
                .collect::<Vec<_>>(),
        )));
        if let Some(error) = &self.rules_error {
            self.window.set_status_tone("warning".into());
            self.window.set_status(error.clone().into());
        }
    }

    pub fn edit_rule(&mut self, index: i32, key: &str, value: &str) {
        if self.window.get_busy() {
            return;
        }
        if let Some(rule) = self.rules.get_mut(index as usize) {
            rule.edit(key, value);
            self.rules_changed = true;
            rule.row.has_credential = crate::site_rules::SiteRuleDraft::parse(
                self.values
                    .get("site_rules")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
            .unwrap_or_default()
            .iter()
            .any(|saved| {
                crate::site_rules::host_identity(&saved.row.host)
                    == crate::site_rules::host_identity(&rule.row.host)
                    && saved.row.has_credential
            });
            self.window
                .get_site_rules()
                .set_row_data(index as usize, rule.row.clone());
        }
    }

    pub fn rule_action(&mut self, index: i32, action: &str) -> Result<(), String> {
        if let Some(error) = &self.rules_error {
            return Err(error.clone());
        }
        if self.window.get_busy() {
            return Ok(());
        }
        let index = index as usize;
        match action {
            "add" if self.rules.len() < 100 => {
                self.rules.push(crate::site_rules::SiteRuleDraft::new())
            }
            "remove" if index < self.rules.len() => {
                self.rules.remove(index);
            }
            "up" if index > 0 && index < self.rules.len() => self.rules.swap(index, index - 1),
            "down" if index < self.rules.len() && index + 1 < self.rules.len() => {
                self.rules.swap(index, index + 1)
            }
            _ => return Ok(()),
        }
        self.rules_changed = true;
        self.render_rules();
        Ok(())
    }

    pub fn credential_host(&self, index: i32) -> Result<String, String> {
        if self.rules_changed {
            return Err("请先保存站点规则，再管理登录信息".into());
        }
        self.rules
            .get(index as usize)
            .map(|rule| rule.row.host.trim().to_owned())
            .filter(|host| !host.is_empty())
            .ok_or_else(|| "请先填写并保存站点域名".into())
    }

    pub fn receive_settings(&mut self, response: &CorePipeResponse, saved: bool) {
        let mut values = settings_values(response);
        let mode = crate::theme::ThemeMode::from_response(Some(response));
        values.insert("theme_mode".into(), mode.code().into());
        self.values = values;
        crate::native_window::apply_dialog_theme(&self.window, mode.is_dark());
        if saved {
            self.dirty.clear();
            self.invalid.clear();
            self.rules_changed = false;
        } else {
            self.dirty
                .retain(|key, dirty_value| self.values.get(key) != Some(dirty_value));
        }
        if !self.rules_changed {
            match crate::site_rules::SiteRuleDraft::parse(
                self.values
                    .get("site_rules")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ) {
                Ok(rules) => {
                    self.rules = rules;
                    self.rules_error = None;
                }
                Err(error) => self.rules_error = Some(error),
            }
            self.render_rules();
        } else {
            let saved_rules = crate::site_rules::SiteRuleDraft::parse(
                self.values
                    .get("site_rules")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
            .unwrap_or_default();
            for (index, rule) in self.rules.iter_mut().enumerate() {
                let has_cred = saved_rules.iter().any(|saved_rule| {
                    crate::site_rules::host_identity(&saved_rule.row.host)
                        == crate::site_rules::host_identity(&rule.row.host)
                        && saved_rule.row.has_credential
                });
                if rule.row.has_credential != has_cred {
                    rule.row.has_credential = has_cred;
                    self.window
                        .get_site_rules()
                        .set_row_data(index, rule.row.clone());
                }
            }
        }
        let selected_group = self.selected_group();
        if saved || (!self.has_unsaved_changes() && !self.has_validation_errors()) {
            self.render(selected_group);
        } else {
            self.sync_clean_fields(selected_group);
        }
    }

    pub fn storage_changes(&self) -> Result<BTreeMap<String, Value>, String> {
        if let Some((key, (_, error))) = self.invalid.first_key_value() {
            let label = FIELDS
                .iter()
                .find(|spec| spec.key == key)
                .map(|spec| spec.label)
                .unwrap_or(key);
            return Err(format!("{label}：{error}"));
        }
        let mut changes = storage_changes(&self.values, &self.dirty);
        if self.rules_changed {
            changes.insert(
                "site_rules".into(),
                crate::site_rules::encode(
                    &self.rules,
                    self.values
                        .get("site_rules")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )?
                .into(),
            );
        }
        Ok(changes)
    }
}

fn validate_setting_text(key: &str, text: &str) -> Result<(), String> {
    if matches!(key, "proxy_url" | "download_dir" | "temp_dir")
        && text.chars().any(char::is_control)
    {
        return Err("设置值不能包含控制字符".into());
    }
    if matches!(
        key,
        "schedule_start" | "schedule_end" | "queue_auto_start_time" | "queue_auto_stop_time"
    ) && !valid_clock(text)
    {
        return Err("计划时间必须使用有效的 HH:mm（00:00 到 23:59）".into());
    }
    Ok(())
}

pub(crate) fn valid_clock(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_digit)
        && &bytes[..2] <= b"23".as_slice()
        && &bytes[3..] <= b"59".as_slice()
}

fn storage_changes(
    values: &BTreeMap<String, Value>,
    dirty: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut result = BTreeMap::new();
    let mut categories_changed = false;
    for (key, value) in dirty {
        if key.starts_with("category_dir_") {
            categories_changed = true;
            continue;
        }
        let storage_key = match key.as_str() {
            "takeover_enabled" => "browser_takeover_enabled",
            "takeover_minimum_bytes" => "browser_takeover_minimum_bytes",
            "quick_download_enabled" => "browser_quick_download_enabled",
            "speed_limit_enabled" => "download_speed_limit_enabled",
            "speed_limit_kib" => "download_speed_limit_kib",
            "hourly_quota_mib" => "download_hourly_quota_mib",
            "schedule_enabled" => "download_speed_schedule_enabled",
            "schedule_start" => "download_speed_schedule_start",
            "schedule_end" => "download_speed_schedule_end",
            "schedule_kib" => "download_speed_schedule_kib",
            "auto_category" => "auto_category_dirs",
            "queue_max" => "queue_max_active",
            "progress_window_enabled" => "download_progress_window_enabled",
            "complete_popup_enabled" => "download_complete_popup_enabled",
            "resume_interrupted" => "resume_interrupted_on_startup",
            "auto_retry_max" => "auto_retry_failed_max",
            other => other,
        };
        result.insert(storage_key.to_owned(), value.clone());
    }
    if categories_changed {
        let category_dirs: serde_json::Map<_, _> = ["media", "program", "archive", "other"]
            .iter()
            .map(|category| {
                let key = format!("category_dir_{category}");
                (
                    (*category).to_owned(),
                    dirty
                        .get(&key)
                        .or_else(|| values.get(&key))
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                )
            })
            .collect();
        result.insert("browser_category_dirs".into(), Value::Object(category_dirs));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schedule_times_require_a_valid_hhmm() {
        for key in [
            "schedule_start",
            "schedule_end",
            "queue_auto_start_time",
            "queue_auto_stop_time",
        ] {
            for valid in ["00:00", "23:59", "08:30", "22:00"] {
                assert!(validate_setting_text(key, valid).is_ok());
            }
            for invalid in [
                "", "26:99", "25:99", "24:00", "12:60", "1:00", "01:0", "+1:00", " 01:00",
                "01:00 ", "ab:cd", "中文a", "1:000",
            ] {
                assert!(
                    validate_setting_text(key, invalid).is_err(),
                    "{key}: {invalid}"
                );
            }
        }
        assert!(validate_setting_text("download_dir", "").is_ok());
    }

    #[test]
    fn proxy_and_directory_edits_reject_controls_before_trimming() {
        for key in ["proxy_url", "download_dir", "temp_dir"] {
            for value in ["\rvalue", "a\0b", "value\n", "a\u{0085}b"] {
                assert!(validate_setting_text(key, value).is_err());
            }
        }
    }

    #[test]
    fn settings_keep_the_passwordless_proxy_identity() {
        let clean = "http://user@proxy:8080";
        {
            let proxy = clean;
            let response = serde_json::from_value(serde_json::json!({
                "type": "settings", "request_id": 1, "proxy_url": proxy,
                "takeover_enabled": true, "takeover_minimum_bytes": 0,
                "speed_limit_kib": 0, "download_dir": ""
            }))
            .unwrap();
            let values = settings_values(&response);
            assert_eq!(values["proxy_url"], clean);
            assert!(validate_setting_text("proxy_url", clean).is_ok());
            assert!(!storage_changes(&values, &BTreeMap::new()).contains_key("proxy_url"));
        }
    }
    #[test]
    fn editing_one_category_keeps_the_other_directories_and_uses_core_storage_keys() {
        let values = BTreeMap::from([
            ("category_dir_media".into(), Value::from("D:/media")),
            ("category_dir_archive".into(), Value::from("D:/archives")),
        ]);
        let dirty = BTreeMap::from([
            ("category_dir_media".into(), Value::from("E:/media")),
            ("speed_limit_kib".into(), Value::from(400)),
        ]);
        let result = storage_changes(&values, &dirty);
        assert_eq!(result["browser_category_dirs"]["archive"], "D:/archives");
        assert_eq!(result["browser_category_dirs"]["media"], "E:/media");
        assert_eq!(result["download_speed_limit_kib"], 400);
        assert!(!result.contains_key("category_dir_media"));
        assert!(!result.contains_key("speed_limit_kib"));
    }

    #[test]
    fn speed_limit_toggle_and_quick_download_map_to_core_storage_keys() {
        let values = BTreeMap::from([
            ("speed_limit_enabled".into(), Value::from(false)),
            ("quick_download_enabled".into(), Value::from(false)),
        ]);
        let dirty = BTreeMap::from([
            ("speed_limit_enabled".into(), Value::from(true)),
            ("quick_download_enabled".into(), Value::from(true)),
        ]);
        let result = storage_changes(&values, &dirty);
        assert_eq!(result["download_speed_limit_enabled"], Value::from(true));
        assert_eq!(result["browser_quick_download_enabled"], Value::from(true));
        assert!(!result.contains_key("speed_limit_enabled"));
        assert!(!result.contains_key("quick_download_enabled"));
        assert!(FIELDS
            .iter()
            .any(|spec| spec.group == Download && spec.key == "speed_limit_enabled"));
        assert!(FIELDS
            .iter()
            .any(|spec| spec.group == Browser && spec.key == "quick_download_enabled"));
    }

    #[test]
    fn transactional_edits_stage_booleans_and_numbers_together() {
        crate::offscreen::OffscreenPlatform::init_test();
        let parent = crate::WorkbenchWindow::new().unwrap();
        let response: CorePipeResponse = serde_json::from_value(serde_json::json!({
            "type": "settings",
            "request_id": 1,
            "takeover_enabled": true,
            "takeover_minimum_bytes": 0,
            "quick_download_enabled": false,
            "clipboard_watch": true,
            "hls_remux_ts_to_mp4": true,
            "av_scan_enabled": false,
            "schedule_enabled": false,
            "schedule_start": "00:00",
            "default_concurrency": 8,
            "speed_limit_enabled": false,
            "speed_limit_kib": 0,
            "download_dir": "D:\\Downloads"
        }))
        .unwrap();
        let mut editor = SettingsEditor::new(&response, &parent).unwrap();
        assert!(!editor.has_unsaved_changes());
        assert!(!editor.has_validation_errors());

        // Boolean and numeric edits stage together and track unsaved state cleanly.
        editor.edit("speed_limit_enabled", "true").unwrap();
        assert!(editor.has_unsaved_changes());
        editor.edit("speed_limit_kib", "2048").unwrap();
        assert!(editor.has_unsaved_changes());
        assert!(!editor.has_validation_errors());

        let staged = editor.storage_changes().unwrap();
        assert_eq!(staged["download_speed_limit_enabled"], Value::from(true));
        assert_eq!(staged["download_speed_limit_kib"], Value::from(2048));

        // Reverting both back to baseline clears dirty and has_unsaved_changes().
        editor.edit("speed_limit_enabled", "false").unwrap();
        assert!(editor.has_unsaved_changes());
        editor.edit("speed_limit_kib", "0").unwrap();
        assert!(!editor.has_unsaved_changes());
        assert!(editor.storage_changes().unwrap().is_empty());

        // Validation errors are tracked until corrected.
        assert!(editor.edit("schedule_start", "25:99").is_err());
        assert!(editor.has_validation_errors());
        editor.edit("schedule_start", "08:30").unwrap();
        assert!(!editor.has_validation_errors());
        assert!(editor.has_unsaved_changes());

        // Site rule edits also mark unsaved changes until save confirmation.
        editor.edit("schedule_start", "00:00").unwrap();
        assert!(!editor.has_unsaved_changes());
        editor.rule_action(0, "add").unwrap();
        assert!(editor.has_unsaved_changes());
        editor.edit_rule(0, "host", "example.com");

        editor.edit("speed_limit_enabled", "true").unwrap();
        editor.edit("speed_limit_kib", "2048").unwrap();
        let committed = editor.storage_changes().unwrap();
        assert_eq!(committed["download_speed_limit_enabled"], Value::from(true));
        assert_eq!(committed["download_speed_limit_kib"], Value::from(2048));
        assert!(committed.contains_key("site_rules"));

        let saved_ack: CorePipeResponse = serde_json::from_value(serde_json::json!({
            "type": "settings",
            "request_id": 2,
            "takeover_enabled": true,
            "takeover_minimum_bytes": 0,
            "quick_download_enabled": false,
            "clipboard_watch": true,
            "hls_remux_ts_to_mp4": true,
            "av_scan_enabled": false,
            "schedule_enabled": false,
            "schedule_start": "00:00",
            "default_concurrency": 8,
            "speed_limit_enabled": true,
            "speed_limit_kib": 2048,
            "download_dir": "D:\\Downloads"
        }))
        .unwrap();
        editor.receive_settings(&saved_ack, true);
        assert!(!editor.has_unsaved_changes());
        assert!(!editor.has_validation_errors());
    }

    #[test]
    fn choice_fields_populate_and_sync_choice_index_across_category_switches() {
        use slint::Model;
        crate::offscreen::OffscreenPlatform::init_test();
        let parent = crate::WorkbenchWindow::new().unwrap();
        let initial: CorePipeResponse = serde_json::from_value(serde_json::json!({
            "type": "settings",
            "request_id": 1,
            "takeover_enabled": true,
            "takeover_minimum_bytes": 0,
            "quick_download_enabled": false,
            "clipboard_watch": true,
            "hls_remux_ts_to_mp4": true,
            "av_scan_enabled": false,
            "schedule_enabled": false,
            "schedule_start": "00:00",
            "default_concurrency": 8,
            "speed_limit_enabled": false,
            "speed_limit_kib": 0,
            "download_dir": "D:\\Downloads",
            "existing_file_policy": "skip",
            "proxy_mode": "manual",
            "theme_mode": "dark"
        }))
        .unwrap();
        let mut editor = SettingsEditor::new(&initial, &parent).unwrap();

        let find_choice = |ed: &SettingsEditor, key: &str| {
            let fields = ed.window.get_fields();
            (0..fields.row_count())
                .filter_map(|i| fields.row_data(i))
                .find(|f| f.key.as_str() == key)
                .unwrap()
        };

        editor.render(Download);
        let policy = find_choice(&editor, "existing_file_policy");
        assert_eq!(policy.choice_index, 2);
        assert_eq!(policy.value.as_str(), "跳过下载");

        editor.render(Advanced);
        let proxy = find_choice(&editor, "proxy_mode");
        assert_eq!(proxy.choice_index, 2);
        assert_eq!(proxy.value.as_str(), "手动代理");

        editor.edit("proxy_mode", "直连").unwrap();
        let updated_proxy = find_choice(&editor, "proxy_mode");
        assert_eq!(updated_proxy.choice_index, 0);
        assert_eq!(updated_proxy.value.as_str(), "直连");

        editor.render(General);
        let theme = find_choice(&editor, "theme_mode");
        assert_eq!(theme.choice_index, 2);
        assert_eq!(theme.value.as_str(), "深色");
    }

    #[test]
    fn external_settings_update_rerenders_clean_controls_and_preserves_unsaved_edits() {
        use slint::Model;
        crate::offscreen::OffscreenPlatform::init_test();
        let parent = crate::WorkbenchWindow::new().unwrap();
        let initial: CorePipeResponse = serde_json::from_value(serde_json::json!({
            "type": "settings",
            "request_id": 1,
            "takeover_enabled": true,
            "takeover_minimum_bytes": 0,
            "quick_download_enabled": false,
            "clipboard_watch": true,
            "hls_remux_ts_to_mp4": true,
            "av_scan_enabled": false,
            "schedule_enabled": false,
            "schedule_start": "00:00",
            "schedule_end": "06:00",
            "default_concurrency": 8,
            "auto_retry_max": 3,
            "speed_limit_enabled": false,
            "speed_limit_kib": 0,
            "download_dir": "D:\\Downloads",
            "category_dir_media": "D:\\Media",
            "category_dir_archive": "D:\\Archives",
            "existing_file_policy": "rename",
            "theme_mode": "dark"
        }))
        .unwrap();
        let mut editor = SettingsEditor::new(&initial, &parent).unwrap();
        let find_field = |ed: &SettingsEditor, key: &str| {
            let fields = ed.window.get_fields();
            (0..fields.row_count())
                .filter_map(|i| fields.row_data(i))
                .find(|f| f.key.as_str() == key)
                .unwrap()
        };

        // 1. Clean editor on "下载": external HUD speed limit change re-renders controls immediately
        //    and keeps dirty state clean (without inverting subsequent edits).
        editor.render(Download);
        assert_eq!(editor.window.get_selected_group().as_str(), "下载");
        assert!(!find_field(&editor, "speed_limit_enabled").checked);
        assert_eq!(find_field(&editor, "speed_limit_kib").value.as_str(), "0");

        let external_hud: CorePipeResponse = serde_json::from_value(serde_json::json!({
            "type": "settings",
            "request_id": 2,
            "takeover_enabled": false,
            "takeover_minimum_bytes": 0,
            "quick_download_enabled": false,
            "clipboard_watch": true,
            "hls_remux_ts_to_mp4": true,
            "av_scan_enabled": false,
            "schedule_enabled": false,
            "schedule_start": "00:00",
            "schedule_end": "06:00",
            "default_concurrency": 8,
            "auto_retry_max": 3,
            "speed_limit_enabled": true,
            "speed_limit_kib": 1024,
            "download_dir": "E:\\UpdatedDownloads",
            "category_dir_media": "D:\\Media",
            "category_dir_archive": "D:\\Archives",
            "existing_file_policy": "skip",
            "theme_mode": "light"
        }))
        .unwrap();
        editor.receive_settings(&external_hud, false);
        assert!(!editor.has_unsaved_changes());
        assert!(find_field(&editor, "speed_limit_enabled").checked);
        assert_eq!(
            find_field(&editor, "speed_limit_kib").value.as_str(),
            "1024"
        );
        assert_eq!(
            find_field(&editor, "existing_file_policy").value.as_str(),
            "跳过下载"
        );
        assert_eq!(find_field(&editor, "existing_file_policy").choice_index, 2);

        // Toggling speed_limit_enabled off from the synced UI properly marks dirty = false!
        editor.edit("speed_limit_enabled", "false").unwrap();
        assert!(editor.has_unsaved_changes());
        editor.edit("speed_limit_enabled", "true").unwrap();
        assert!(!editor.has_unsaved_changes());

        // 2. Dirty editor: user stages default_concurrency=16, speed_limit_kib=2048, and
        //    category_dir_media="F:\\MyMedia", plus an invalid schedule_start draft.
        editor.edit("default_concurrency", "16").unwrap();
        editor.edit("speed_limit_kib", "2048").unwrap();
        editor.edit("category_dir_media", "F:\\MyMedia").unwrap();
        editor.render(Schedule);
        assert!(editor.edit("schedule_start", "25:99").is_err());
        editor.render(Schedule);
        assert!(editor.has_unsaved_changes());
        assert!(editor.has_validation_errors());

        // External change updates schedule_end ("06:00" -> "07:30"), category_dir_archive
        // ("D:\\Archives" -> "G:\\ExtArchives"), auto_retry_max (3 -> 5), and speed_limit_kib (1024 -> 512).
        let external_while_dirty: CorePipeResponse = serde_json::from_value(serde_json::json!({
            "type": "settings",
            "request_id": 3,
            "takeover_enabled": false,
            "takeover_minimum_bytes": 0,
            "quick_download_enabled": false,
            "clipboard_watch": true,
            "hls_remux_ts_to_mp4": true,
            "av_scan_enabled": false,
            "schedule_enabled": false,
            "schedule_start": "01:00",
            "schedule_end": "07:30",
            "default_concurrency": 8,
            "auto_retry_max": 5,
            "speed_limit_enabled": true,
            "speed_limit_kib": 512,
            "download_dir": "E:\\UpdatedDownloads",
            "category_dir_media": "D:\\Media",
            "category_dir_archive": "G:\\ExtArchives",
            "existing_file_policy": "skip",
            "theme_mode": "light"
        }))
        .unwrap();
        editor.receive_settings(&external_while_dirty, false);

        // Invalid draft on "计划" is preserved while non-conflicting schedule_end updates in place!
        assert_eq!(
            find_field(&editor, "schedule_start").value.as_str(),
            "25:99"
        );
        assert_eq!(find_field(&editor, "schedule_end").value.as_str(), "07:30");
        assert!(editor.has_validation_errors());

        // Fix invalid schedule_start back to Core's new baseline ("01:00") -> clears error without marking schedule_start dirty!
        editor.edit("schedule_start", "01:00").unwrap();
        assert!(!editor.has_validation_errors());

        // Switch to "下载": user's dirty edits (16, 2048) stay intact while external auto_retry_max=5 is shown!
        editor.render(Download);
        assert_eq!(
            find_field(&editor, "default_concurrency").value.as_str(),
            "16"
        );
        assert_eq!(
            find_field(&editor, "speed_limit_kib").value.as_str(),
            "2048"
        );
        assert_eq!(find_field(&editor, "auto_retry_max").value.as_str(), "5");

        // Saving merges non-conflicting category_dir_archive ("G:\\ExtArchives") with dirty category_dir_media ("F:\\MyMedia")!
        let changes = editor.storage_changes().unwrap();
        assert_eq!(changes["default_concurrency"], Value::from(16));
        assert_eq!(changes["download_speed_limit_kib"], Value::from(2048));
        assert_eq!(changes["browser_category_dirs"]["media"], "F:\\MyMedia");
        assert_eq!(
            changes["browser_category_dirs"]["archive"],
            "G:\\ExtArchives"
        );
        assert!(!changes.contains_key("auto_retry_failed_max"));
        assert!(!changes.contains_key("download_speed_schedule_start"));
    }
}
