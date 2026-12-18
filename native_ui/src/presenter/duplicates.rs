//! Duplicates.

use crate::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DuplicateMatchKind {
    SameUrl,
    SameTargetPath,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DuplicateMatch<'a> {
    pub(crate) task: &'a TaskSnapshot,
    pub(crate) kind: DuplicateMatchKind,
}

pub(crate) fn is_cancelled_task(status: &str) -> bool {
    status_eq(status, hls_client::TaskStatus::Canceled)
}

pub(crate) fn is_adaptive_kind(kind: ResourceKind) -> bool {
    matches!(kind, ResourceKind::Hls | ResourceKind::Dash)
}

pub(crate) fn normalized_target_path_key(dir: &str, filename: &str) -> Option<String> {
    let dir = dir.trim().replace('/', "\\");
    let dir = dir.trim_end_matches('\\');
    let filename = filename.trim();
    if dir.is_empty() || filename.is_empty() {
        return None;
    }
    Some(format!(
        "{}\\{}",
        dir.to_lowercase(),
        filename.to_lowercase()
    ))
}

pub(crate) fn task_target_path_keys(task: &TaskSnapshot, hls_remux_ts_to_mp4: bool) -> Vec<String> {
    let output = task
        .output_path
        .trim()
        .rsplit_once(['\\', '/'])
        .and_then(|(dir, name)| normalized_target_path_key(dir, name));
    if crate::presenter::status_eq(&task.status, hls_client::TaskStatus::Completed) {
        if let Some(key) = output {
            return vec![key];
        }
    }
    if !task.download_dir.trim().is_empty() {
        // Active workers keep the remux option captured at startup.
        let task_remux = hls_remux_ts_to_mp4 && !task_is_active(&task.status);
        let keys: Vec<String> = hls_client::media_ext::download_output_filename_candidates(
            &task.filename,
            &task.url,
            task.resource_kind,
            false,
            task_remux,
        )
        .into_iter()
        .filter_map(|filename| normalized_target_path_key(&task.download_dir, &filename))
        .collect();
        if !keys.is_empty() {
            return keys;
        }
    }
    output.into_iter().collect()
}

pub(crate) fn explicit_filename_from_url(url: &str) -> Option<&str> {
    let without_tail = url.split(['?', '#']).next().unwrap_or(url).trim();
    let path = match without_tail.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map(|(_, path)| path).unwrap_or(""),
        None => without_tail,
    };
    path.rsplit('/').find(|part| !part.is_empty())
}

pub(crate) fn url_without_signing_params(value: &str) -> String {
    let without_fragment = value.split('#').next().unwrap_or(value).trim();
    if without_fragment.is_empty() {
        return String::new();
    }
    hls_client::canonical_resource_key(without_fragment)
}

pub(crate) fn find_duplicate_match_with_remux<'a>(
    tasks: &'a [TaskSnapshot],
    task_variants: &HashMap<String, VariantSelection>,
    offer: &ResourceOffer,
    target_dir: &str,
    target_filename: &str,
    hls_remux_ts_to_mp4: bool,
) -> Option<DuplicateMatch<'a>> {
    let want_url = canonical_url(&offer.url);
    let offer_variant = VariantSelection::from_offer(offer);
    let is_adaptive = is_adaptive_kind(offer.resource_kind);
    // 浏览器已完成的本地文件（POST、带 Cookie 的 GET 等）共用同一个占位地址，
    // 地址相同不代表是同一个文件；这类交接只按来源页面和目标路径判重。
    let url_identifies_resource = offer
        .local_source_path
        .as_deref()
        .is_none_or(|path| path.trim().is_empty());
    if url_identifies_resource && !want_url.is_empty() {
        if let Some(task) = tasks.iter().find(|task| {
            if task.resource_kind != offer.resource_kind || canonical_url(&task.url) != want_url {
                return false;
            }
            if let Some(existing) = task_variants.get(&task.task_id) {
                return *existing == offer_variant;
            }
            !(is_adaptive && offer_variant.is_explicit())
        }) {
            return Some(DuplicateMatch {
                task,
                kind: DuplicateMatchKind::SameUrl,
            });
        }
    }
    let offer_name = if !target_filename.trim().is_empty() {
        target_filename.trim()
    } else if !offer.filename.trim().is_empty() {
        offer.filename.trim()
    } else {
        explicit_filename_from_url(&offer.url).unwrap_or("")
    };
    let offer_name_lower = offer_name.to_lowercase();
    let same_kind = |task: &&TaskSnapshot| {
        !is_adaptive
            && task.resource_kind == offer.resource_kind
            && !is_cancelled_task(&task.status)
    };

    // 4. Same URL after stripping rotating presigned CDN query params + same filename.
    let offer_stripped_url = url_without_signing_params(&offer.url);
    if url_identifies_resource && !offer_stripped_url.is_empty() && !offer_name_lower.is_empty() {
        if let Some(task) = tasks.iter().filter(same_kind).find(|task| {
            task.filename.trim().to_lowercase() == offer_name_lower
                && url_without_signing_params(&task.url) == offer_stripped_url
        }) {
            return Some(DuplicateMatch {
                task,
                kind: DuplicateMatchKind::SameUrl,
            });
        }
    }

    // 3. Same non-empty canonical source_page_url + same filename (e.g. GitHub Release clicks).
    let offer_page = canonical_url(&offer.source_page_url).trim();
    if !offer_page.is_empty() && !offer_name_lower.is_empty() {
        if let Some(task) = tasks.iter().filter(same_kind).find(|task| {
            task.filename.trim().to_lowercase() == offer_name_lower
                && canonical_url(&task.source_page_url).trim() == offer_page
        }) {
            return Some(DuplicateMatch {
                task,
                kind: DuplicateMatchKind::SameUrl,
            });
        }
    }

    // 2. Same resolved target file path (download_dir + filename, case-insensitive).
    let want_paths: Vec<String> = if offer_name.is_empty() {
        Vec::new()
    } else {
        hls_client::media_ext::download_output_filename_candidates(
            offer_name,
            &offer.url,
            offer.resource_kind,
            !offer.audio_url.trim().is_empty(),
            hls_remux_ts_to_mp4,
        )
        .into_iter()
        .filter_map(|output_name| normalized_target_path_key(target_dir, &output_name))
        .collect()
    };
    if !want_paths.is_empty() {
        if let Some(task) = tasks
            .iter()
            .filter(|task| {
                !is_cancelled_task(&task.status)
                    && (!is_adaptive || task.resource_kind != offer.resource_kind)
            })
            .find(|task| {
                task_target_path_keys(task, hls_remux_ts_to_mp4)
                    .iter()
                    .any(|key| want_paths.contains(key))
            })
        {
            return Some(DuplicateMatch {
                task,
                kind: DuplicateMatchKind::SameTargetPath,
            });
        }
    }

    None
}

// 打开确认窗和编辑保存目标都要判重。只读取任务，避免每次按键复制全部下载历史。
pub(crate) fn confirm_duplicate_notice(
    state: &EventLoopState,
    offer: &ResourceOffer,
    dir: &str,
    filename: &str,
    remux: bool,
) -> (String, String) {
    let variants = state
        .known_task_variants
        .lock()
        .map(|v| v.clone())
        .unwrap_or_default();
    let Ok(tasks) = state.known_tasks.lock() else {
        return Default::default();
    };
    find_duplicate_match_with_remux(tasks.tasks(), &variants, offer, dir, filename, remux)
        .map(format_duplicate_notice)
        .unwrap_or_default()
}

pub(crate) fn format_duplicate_notice(found: DuplicateMatch<'_>) -> (String, String) {
    let prefix = match found.kind {
        DuplicateMatchKind::SameUrl => "已有同一地址的任务",
        DuplicateMatchKind::SameTargetPath => "已有同一文件的任务",
    };
    (
        format!(
            "{prefix}：{}（{}）",
            found.task.filename,
            task_status_label(&found.task.status)
        ),
        found.task.task_id.clone(),
    )
}
