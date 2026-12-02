//! 扩展名分类表。Core 侧曾经有三处各自写字面量，已收成此处三个具名常量。
//!
//! **注意这是三张表，不是一张，且它们的成员有意不同**，不要合并：
//!
//! - [`MEDIA_FOLDER_EXTENSIONS`]：`category.rs::download_category` 用它决定**归哪个
//!   分类文件夹**。图片（jpg/png/gif/webp）和 mpd 算媒体——它们是媒体文件。
//! - [`MEDIA_PLAYABLE_EXTENSIONS`]：`core_runtime::completed_actions` 用它决定**要不
//!   要给"播放"动作**。图片没有"播放"语义，mpd 是 DASH 清单也不该直接播，所以不含。
//! - [`EXECUTABLE_EXTENSIONS`]："分类文件夹"与"启动"动作共用这一份，两处一致。
//!
//! `playable_is_subset_of_folder` 钉住了 playable ⊂ folder：将来只改一边，那条测试会
//! 提醒你是有意的还是漏了。

/// 归"媒体"分类文件夹的扩展名。由共享客户端分类逻辑统一使用。
pub const MEDIA_FOLDER_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "ts", "mp3", "m4a", "flac", "wav", "ac3", "aac",
    "3gp", "flv", "m2ts", "mka", "mpd", "mpeg", "mpg", "ogg", "opus", "wma", "wmv", "jpg", "png",
    "gif", "webp",
];

/// 可给"播放"动作的扩展名。是 [`MEDIA_FOLDER_EXTENSIONS`] 的真子集：去掉图片与 mpd。
pub const MEDIA_PLAYABLE_EXTENSIONS: &[&str] = &[
    "3gp", "aac", "ac3", "avi", "flac", "flv", "m2ts", "m4a", "m4v", "mka", "mkv", "mov", "mp3",
    "mp4", "mpeg", "mpg", "ogg", "opus", "ts", "wav", "webm", "wma", "wmv",
];

/// 可执行／安装包扩展名。"分类文件夹"与"启动"动作共用这一份。
pub const EXECUTABLE_EXTENSIONS: &[&str] =
    &["appx", "bat", "cmd", "com", "exe", "msi", "msix", "ps1"];

/// The published filename for a merged MP4, preserving titles such as "Episode 1.2".
pub fn normalize_mp4_filename(name: &str) -> String {
    let name = name.trim();
    let path = std::path::Path::new(name);
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if ext.eq_ignore_ascii_case("mp4") {
        return name.to_owned();
    }
    let base = if matches!(
        ext.to_ascii_lowercase().as_str(),
        "m3u8" | "m3u" | "mpd" | "ts" | "m4s" | "webm" | "mkv" | "flv" | "mov" | "avi"
    ) {
        path.file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(name)
    } else {
        name
    };
    // Reserve four UTF-16 units for the suffix within NTFS's filename limit.
    let mut remaining = 251;
    let mut clipped = String::new();
    for ch in base.chars() {
        let width = ch.len_utf16();
        if width > remaining {
            break;
        }
        remaining -= width;
        clipped.push(ch);
    }
    let stem = clipped.trim_end_matches([' ', '.']);
    let stem = if stem.is_empty() { "download" } else { stem };
    format!("{stem}.mp4")
}

/// Applies the same filename rules used when publishing downloaded media and files.
pub fn download_output_filename(
    filename: &str,
    url: &str,
    kind: crate::ResourceKind,
    separate_audio: bool,
) -> String {
    use crate::ResourceKind;
    let name = crate::request_validation::safe_filename(filename, url);
    if matches!(
        kind,
        ResourceKind::Hls | ResourceKind::Dash | ResourceKind::Live
    ) || (kind == ResourceKind::File && separate_audio)
    {
        normalize_mp4_filename(&name)
    } else {
        name
    }
}

/// Candidate published filenames for target-conflict detection.
///
/// When `hls_remux_ts_to_mp4` is disabled, TS-segmented HLS/Live tasks can publish as `.ts`
/// through content sniffing while fMP4 or muxed streams still publish as `.mp4`.
pub fn download_output_filename_candidates(
    filename: &str,
    url: &str,
    kind: crate::ResourceKind,
    separate_audio: bool,
    hls_remux_ts_to_mp4: bool,
) -> Vec<String> {
    use crate::ResourceKind;
    let primary = download_output_filename(filename, url, kind, separate_audio);
    let mut candidates = vec![primary.clone()];
    if !hls_remux_ts_to_mp4 && matches!(kind, ResourceKind::Hls | ResourceKind::Live) {
        let len = primary.len();
        if len > 4
            && primary.is_char_boundary(len - 4)
            && primary[len - 4..].eq_ignore_ascii_case(".mp4")
        {
            candidates.push(format!("{}.ts", &primary[..len - 4]));
        }
    }
    candidates
}

pub fn download_category(filename: &str, url: &str, kind: crate::ResourceKind) -> &'static str {
    if matches!(
        kind,
        crate::ResourceKind::Hls | crate::ResourceKind::Dash | crate::ResourceKind::Live
    ) {
        return "media";
    }
    let name = if filename.trim().is_empty() {
        url
    } else {
        filename
    };
    let ext = extension(name).to_ascii_lowercase();
    // 两张扩展名表都在 media_ext.rs：folder 表定"归哪个文件夹"，与 completed_actions
    // 的 playable 表**有意不同**（图片算媒体但没有播放语义），三张表由那里的守卫测试钉住。
    if crate::media_ext::MEDIA_FOLDER_EXTENSIONS.contains(&ext.as_str()) {
        "media"
    } else if crate::media_ext::EXECUTABLE_EXTENSIONS.contains(&ext.as_str()) {
        "program"
    } else if matches!(
        ext.as_str(),
        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "iso"
    ) {
        "archive"
    } else {
        "other"
    }
}

fn extension(path: &str) -> &str {
    let name = path.split(['?', '#']).next().unwrap_or(path);
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    file.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playable_is_subset_of_folder() {
        // playable 必须整体落在 folder 里，否则会出现"可播放但不归媒体"的自相矛盾。
        let missing: Vec<&str> = MEDIA_PLAYABLE_EXTENSIONS
            .iter()
            .copied()
            .filter(|ext| !MEDIA_FOLDER_EXTENSIONS.contains(ext))
            .collect();
        assert!(
            missing.is_empty(),
            "playable 里有 folder 没有的扩展名：{missing:?}"
        );
    }

    #[test]
    fn folder_strictly_contains_images_which_are_not_playable() {
        // 语义要反过来钉住：图片在 folder 里、不在 playable 里。若哪天这条失败，
        // 说明有人无意中把两份表合并了——那会让"播放"出现在图片任务上。
        for image in ["jpg", "png", "gif", "webp"] {
            assert!(
                MEDIA_FOLDER_EXTENSIONS.contains(&image),
                "{image} 应归媒体文件夹"
            );
            assert!(
                !MEDIA_PLAYABLE_EXTENSIONS.contains(&image),
                "{image} 不该有播放动作"
            );
        }
    }

    #[test]
    fn no_duplicates_within_each_table() {
        for (name, table) in [
            ("folder", MEDIA_FOLDER_EXTENSIONS),
            ("playable", MEDIA_PLAYABLE_EXTENSIONS),
            ("executable", EXECUTABLE_EXTENSIONS),
        ] {
            let mut sorted = table.to_vec();
            sorted.sort_unstable();
            let before = sorted.len();
            sorted.dedup();
            assert_eq!(before, sorted.len(), "{name} 表里有重复项");
        }
    }

    #[test]
    fn hls_non_remux_candidates_include_ts_alongside_mp4() {
        use crate::ResourceKind;
        assert_eq!(
            download_output_filename_candidates(
                "clip.m3u8",
                "https://cdn.example.test/clip.m3u8",
                ResourceKind::Hls,
                false,
                true,
            ),
            vec!["clip.mp4"]
        );
        assert_eq!(
            download_output_filename_candidates(
                "clip.m3u8",
                "https://cdn.example.test/clip.m3u8",
                ResourceKind::Hls,
                false,
                false,
            ),
            vec!["clip.mp4", "clip.ts"]
        );
        assert_eq!(
            download_output_filename_candidates(
                "Episode 1.2",
                "https://cdn.example.test/live.m3u8",
                ResourceKind::Live,
                false,
                false,
            ),
            vec!["Episode 1.2.mp4", "Episode 1.2.ts"]
        );
        assert_eq!(
            download_output_filename_candidates(
                "clip.mpd",
                "https://cdn.example.test/clip.mpd",
                ResourceKind::Dash,
                false,
                false,
            ),
            vec!["clip.mp4"]
        );
    }
}
