//! Format.

use crate::*;

pub(crate) fn filename_from_url(url: &str) -> String {
    url.split(['?', '#'])
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .find(|item| !item.is_empty())
        .unwrap_or("download")
        .to_string()
}

pub(crate) fn safe_display_url(value: &str) -> String {
    let without_tail = value.split(['?', '#']).next().unwrap_or(value).trim();
    let Some((_, location)) = without_tail.split_once("://") else {
        return without_tail.chars().take(180).collect();
    };
    let (authority, path) = location.split_once('/').unwrap_or((location, ""));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let tail = path
        .split('/')
        .filter(|part| !part.is_empty())
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("/");
    let shown = if tail.is_empty() {
        host.to_string()
    } else {
        format!("{host}/{tail}")
    };
    shown.chars().take(180).collect()
}

pub(crate) fn url_host(value: &str) -> String {
    let location = value
        .split_once("://")
        .map(|(_, tail)| tail)
        .unwrap_or(value);
    location
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn file_extension(filename: &str) -> Option<String> {
    filename
        .split(['?', '#'])
        .next()
        .unwrap_or(filename)
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .filter(|extension| !extension.is_empty() && extension.len() <= 12)
}

pub(crate) fn resource_kind_label(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Hls => "HLS",
        ResourceKind::Dash => "DASH",
        ResourceKind::Live => "直播",
        ResourceKind::Ftp => "FTP",
        ResourceKind::Sftp => "SFTP",
        ResourceKind::File => "HTTP",
    }
}

pub(crate) fn format_bitrate(bits_per_sec: u64) -> String {
    if bits_per_sec >= 1_000_000 {
        format!("{:.1} Mbps", bits_per_sec as f64 / 1_000_000.0)
    } else if bits_per_sec >= 1_000 {
        format!("{} kbps", bits_per_sec / 1_000)
    } else {
        format!("{bits_per_sec} bps")
    }
}

pub(crate) fn concise_variant_hint(variant_id: &str) -> Option<String> {
    let trimmed = variant_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        let clean = safe_display_url(trimmed);
        let leaf = clean
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .unwrap_or(&clean);
        return Some(leaf.chars().take(40).collect());
    }
    Some(trimmed.chars().take(40).collect())
}

pub(crate) fn format_resource_meta(offer: &ResourceOffer, filename: &str) -> String {
    let extension =
        file_extension(filename).map_or_else(|| "未知后缀".into(), |ext| format!(".{ext}"));
    let size = if offer.size > 0 {
        format_bytes(offer.size)
    } else {
        "大小未知".into()
    };
    let mut parts = vec![
        resource_kind_label(offer.resource_kind).to_string(),
        extension,
        size,
    ];
    if offer.preferred_height > 0 {
        parts.push(format!("{}p", offer.preferred_height));
    }
    if offer.preferred_bandwidth > 0 {
        parts.push(format_bitrate(offer.preferred_bandwidth));
    }
    if offer.preferred_height == 0 && offer.preferred_bandwidth == 0 {
        if let Some(hint) = concise_variant_hint(&offer.preferred_variant_id) {
            parts.push(format!("轨道 {hint}"));
        }
    }
    parts.join(" · ")
}

pub(crate) fn format_request_details(offer: &ResourceOffer) -> String {
    let method = offer.request_method.trim().to_ascii_uppercase();
    let mut parts = vec![format!(
        "请求方式：{}",
        if method.is_empty() { "GET" } else { &method }
    )];
    let mime = offer.mime_type.trim();
    if !mime.is_empty() {
        parts.push(format!("内容类型：{mime}"));
    }
    if offer.preferred_height > 0 {
        parts.push(format!("清晰度：{}p", offer.preferred_height));
    }
    if offer.preferred_bandwidth > 0 {
        parts.push(format!(
            "码率：{}",
            format_bitrate(offer.preferred_bandwidth)
        ));
    }
    if let Some(hint) = concise_variant_hint(&offer.preferred_variant_id) {
        parts.push(format!("轨道：{hint}"));
    }
    parts.join(" · ")
}

pub(crate) fn canonical_url(value: &str) -> &str {
    value
        .split('#')
        .next()
        .unwrap_or(value)
        .trim_end_matches('/')
}

/// Whether a wire status is `expected` (aliases such as "error" resolve via `TaskStatus::parse`).
pub(crate) fn status_eq(status: &str, expected: hls_client::TaskStatus) -> bool {
    hls_client::TaskStatus::parse(status) == Some(expected)
}

/// Name shown for a task: the output filename, else the title, else the task id.
/// A task that fails before the engine settles on a filename has only a title.
pub(crate) fn task_display_name(task: &TaskSnapshot) -> &str {
    [&task.filename, &task.title, &task.task_id]
        .into_iter()
        .find(|name| !name.is_empty())
        .map_or("", String::as_str)
}

pub(crate) fn task_status_label(status: &str) -> &str {
    match hls_client::TaskStatus::parse(status) {
        Some(kind) => kind.label(),
        None => status,
    }
}

pub(crate) fn task_progress(task: &TaskSnapshot) -> f32 {
    if status_eq(&task.status, hls_client::TaskStatus::Completed) {
        return 1.0;
    }
    if !task.is_live
        && matches!(task.resource_kind, ResourceKind::Hls | ResourceKind::Dash)
        && task.total_ranges > 0
    {
        return (task.completed_ranges as f32 / task.total_ranges as f32).clamp(0.0, 1.0);
    }
    task.total_bytes
        .filter(|total| *total > 0)
        .map(|total| task.downloaded_bytes as f32 / total as f32)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0)
}

pub(crate) fn build_segment_blocks(task: &TaskSnapshot) -> Vec<SegmentBlock> {
    if !task.connection_parts.is_empty() {
        let total = task
            .total_bytes
            .unwrap_or_else(|| {
                task.connection_parts
                    .last()
                    .map(|part| part.end.saturating_add(1))
                    .unwrap_or(0)
            })
            .max(1) as f32;
        return task
            .connection_parts
            .iter()
            .map(|part| {
                let span = part.end.saturating_sub(part.start).saturating_add(1).max(1);
                let width_ratio = span as f32 / total;
                let fill_ratio = match part.state.as_str() {
                    "done" => 1.0,
                    "active" => part.done.min(span) as f32 / span as f32,
                    _ => 0.0,
                };
                SegmentBlock {
                    width_ratio,
                    fill_ratio,
                    state: part.state.clone().into(),
                }
            })
            .collect();
    }
    if !task.is_live && task.total_ranges > 1 {
        let buckets = task.total_ranges.min(32);
        let done_buckets = ((task.completed_ranges.min(task.total_ranges) * buckets)
            / task.total_ranges)
            .min(buckets);
        let active_buckets =
            u64::from(task.active_workers).min(buckets.saturating_sub(done_buckets));
        return (0..buckets)
            .map(|index| {
                let (state, fill_ratio) = if index < done_buckets {
                    ("done", 1.0)
                } else if index < done_buckets + active_buckets {
                    ("active", 0.0)
                } else {
                    ("queued", 0.0)
                };
                SegmentBlock {
                    width_ratio: 1.0 / buckets as f32,
                    fill_ratio,
                    state: state.into(),
                }
            })
            .collect();
    }
    Vec::new()
}

pub(crate) fn format_connection_summary(task: &TaskSnapshot) -> String {
    let hint = task.connection_hint.trim();
    let header = if hint.is_empty() {
        format!(
            "{} 个活动连接 · 已完成 {}/{} 分段",
            task.active_workers, task.completed_ranges, task.total_ranges
        )
    } else {
        format!(
            "{} 个活动连接 · 已完成 {}/{} 分段 · {hint}",
            task.active_workers, task.completed_ranges, task.total_ranges
        )
    };
    if task.connection_parts.is_empty() {
        return header;
    }
    let max_shown = 16usize;
    let mut lines = Vec::with_capacity(task.connection_parts.len().min(max_shown) + 2);
    lines.push(header);
    for (index, part) in task.connection_parts.iter().enumerate().take(max_shown) {
        let state_label = match part.state.as_str() {
            "done" => "已完成",
            "active" => "传输中",
            "queued" => "待分配",
            other => other,
        };
        lines.push(format!(
            "分段 #{:02}  {} – {}（已落盘 {}）· {}",
            index + 1,
            format_bytes(part.start),
            format_bytes(part.end),
            format_bytes(part.done),
            state_label
        ));
    }
    if task.connection_parts.len() > max_shown {
        lines.push(format!(
            "… 其余 {} 个分段已在上方动态分段条中汇总显示",
            task.connection_parts.len() - max_shown
        ));
    }
    lines.join("\n")
}

pub(crate) fn format_speed(bytes_per_sec: u64) -> String {
    format!("{}/s", format_bytes(bytes_per_sec))
}

/// Playback position or remaining time: "m:ss", or "h:mm:ss" from one hour up.
pub(crate) fn format_clock(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

/// A speed limit in KiB/s as shown on the workbench pill and the progress window.
pub(crate) fn format_speed_limit(kib: u64) -> String {
    if kib >= 1024 {
        if kib.is_multiple_of(1024) {
            format!("{} MB/s", kib / 1024)
        } else {
            format!("{:.1} MB/s", kib as f64 / 1024.0)
        }
    } else {
        format!("{kib} KB/s")
    }
}

/// "done / total · speed" line shared by the inspector and the details window.
pub(crate) fn format_transfer(task: &TaskSnapshot, speed_bytes_per_sec: u64) -> String {
    format!(
        "{} / {} · {}",
        format_bytes(task.downloaded_bytes),
        task.total_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "未知".into()),
        format_speed(speed_bytes_per_sec)
    )
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Core's power actions (`completion_power_action`, queue `completion_action`).
/// The UI keeps the wire code and derives the product label from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerAction {
    None,
    Shutdown,
    Sleep,
    Hibernate,
}

impl PowerAction {
    /// Dropdown order used by the settings window and the queue editor
    /// (`ui/queues.slint` lists the same labels in this order).
    pub(crate) const ALL: [Self; 4] = [Self::None, Self::Shutdown, Self::Sleep, Self::Hibernate];

    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Shutdown => "shutdown",
            Self::Sleep => "sleep",
            Self::Hibernate => "hibernate",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "无操作",
            Self::Shutdown => "关机",
            Self::Sleep => "睡眠",
            Self::Hibernate => "休眠",
        }
    }

    /// Parses a wire code. An empty code is Core's "no action".
    pub(crate) fn parse(code: &str) -> Option<Self> {
        match code.trim() {
            "" => Some(Self::None),
            code => Self::ALL.into_iter().find(|action| action.code() == code),
        }
    }

    /// Maps a label a Slint combo box handed back to its action.
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.label() == label)
    }
}

/// `(code, label)` pairs for the settings window's choice field.
pub(crate) const POWER_ACTION_CHOICES: [(&str, &str); 4] = [
    (PowerAction::ALL[0].code(), PowerAction::ALL[0].label()),
    (PowerAction::ALL[1].code(), PowerAction::ALL[1].label()),
    (PowerAction::ALL[2].code(), PowerAction::ALL[2].label()),
    (PowerAction::ALL[3].code(), PowerAction::ALL[3].label()),
];

/// Label for a pending power action announced by Core.
pub(crate) fn power_label(action: &str) -> &'static str {
    match PowerAction::parse(action) {
        Some(action) if action != PowerAction::None => action.label(),
        _ => "系统操作",
    }
}

/// Approximate display width: CJK / full-width characters count 2, everything else 1.
fn display_units(ch: char) -> usize {
    if (ch as u32) < 0x1100 {
        1
    } else {
        2
    }
}

/// Display units kept visible at the end of a long name (episode number + extension).
const NAME_TAIL_UNITS: usize = 14;

/// Splits a long filename for middle elision: the UI elides `head` and always shows `tail`,
/// so series files that differ only near the end ("…第 01 集.mp4") stay distinguishable.
/// Short names come back whole with an empty tail.
pub(crate) fn split_name_tail(name: &str) -> (String, String) {
    let total: usize = name.chars().map(display_units).sum();
    if total <= NAME_TAIL_UNITS * 2 {
        return (name.to_owned(), String::new());
    }
    let mut used = 0;
    let mut split = name.len();
    for (index, ch) in name.char_indices().rev() {
        used += display_units(ch);
        if used > NAME_TAIL_UNITS {
            break;
        }
        split = index;
    }
    // Keep separating spaces with the head so an elided head reads "…" right before the tail.
    let tail = name[split..].trim_start();
    let split = name.len() - tail.len();
    (name[..split].to_owned(), tail.to_owned())
}
