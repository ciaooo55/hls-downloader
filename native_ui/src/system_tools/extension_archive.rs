//! Extension archive.

use super::*;
use std::io::{Cursor, Read, Write};
use zip::unstable::format::blocks::{Zip32CentralDirectoryEnd, ZipCentralEntryBlock};
use zip::ZipArchive;

type ExtensionZip<'a> = ZipArchive<Cursor<&'a [u8]>>;

pub(super) fn read_extension_zip(zip_path: &Path) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(zip_path)
        .map_err(|error| format!("无法读取扩展压缩包 {}: {error}", zip_path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("无法读取扩展压缩包 {}: {error}", zip_path.display()))?;
    if !meta.is_file() {
        return Err("扩展压缩包路径不是普通文件".into());
    }
    if !(22..=MAX_EXTENSION_ARCHIVE_BYTES).contains(&meta.len()) {
        return Err("扩展压缩包大小异常，已拒绝读取".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_EXTENSION_ARCHIVE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取扩展压缩包失败 {}: {error}", zip_path.display()))?;
    Ok(bytes)
}

pub(super) fn validate_zip_entry_path(raw_name: &str) -> Result<(&str, bool), String> {
    if raw_name.is_empty()
        || raw_name.len() > 240
        || raw_name.contains('\\')
        || raw_name.contains(':')
        || raw_name.starts_with('/')
        || raw_name.chars().any(char::is_control)
    {
        return Err(format!("扩展压缩包包含非法条目路径：{raw_name}"));
    }
    let (trimmed, is_dir) = match raw_name.strip_suffix('/') {
        Some(dir_path) => (dir_path, true),
        None => (raw_name, false),
    };
    if trimmed.is_empty() {
        return Err("扩展压缩包包含空目录条目".into());
    }
    for segment in trimmed.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.ends_with([' ', '.'])
            || is_windows_reserved_name(segment)
        {
            return Err(format!("扩展压缩包包含不安全的路径段：{raw_name}"));
        }
    }
    Ok((trimmed, is_dir))
}

pub(super) fn validate_extension_zip_entries(bytes: &[u8]) -> Result<ExtensionZip<'_>, String> {
    if !(22..=MAX_EXTENSION_ARCHIVE_BYTES).contains(&(bytes.len() as u64)) {
        return Err("扩展压缩包格式无效或体积超限".into());
    }
    let (footer_at, footer) = (bytes.len().saturating_sub(22 + 65_535)..=bytes.len() - 22)
        .rev()
        .filter(|&at| bytes[at..].starts_with(b"PK\x05\x06"))
        .find_map(|at| {
            let mut record = &bytes[at..];
            let footer = Zip32CentralDirectoryEnd::parse(&mut record).ok()?;
            record.is_empty().then_some((at, footer))
        })
        .ok_or("扩展压缩包缺少有效的 ZIP 目录尾记录")?;
    let count = usize::from(footer.number_of_files);
    if footer.may_be_zip64()
        || footer.disk_number != 0
        || footer.disk_with_central_directory != 0
        || footer.number_of_files_on_this_disk != footer.number_of_files
        || !(1..=MAX_EXTENSION_ENTRIES).contains(&count)
    {
        return Err("扩展压缩包条目数量或分卷属性不受支持".into());
    }
    let directory_start = footer.central_directory_offset as usize;
    let directory_end = directory_start
        .checked_add(footer.central_directory_size as usize)
        .filter(|&end| end <= footer_at)
        .ok_or("扩展压缩包中央目录越界")?;
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(zip_error)?;
    if archive.len() != count || archive.central_directory_start() != directory_start as u64 {
        return Err("扩展压缩包中央目录长度不匹配".into());
    }
    let mut directory = &bytes[directory_start..directory_end];
    let mut total = 0u64;
    let mut paths = HashSet::new();
    let mut has_manifest = false;
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).map_err(zip_error)?;
        let header = ZipCentralEntryBlock::parse(&mut directory).map_err(zip_error)?;
        let variable_len = usize::from(header.file_name_length)
            + usize::from(header.extra_field_length)
            + usize::from(header.file_comment_length);
        let (fields, rest) = directory
            .split_at_checked(variable_len)
            .ok_or("扩展压缩包条目元数据越界")?;
        directory = rest;
        if header.disk_number != 0 {
            return Err("扩展压缩包不支持分卷条目".into());
        }
        if header.compressed_size == u32::MAX || header.uncompressed_size == u32::MAX {
            return Err("扩展压缩包不支持 ZIP64 条目".into());
        }
        if entry.flags().is_encrypted() {
            return Err("扩展压缩包不支持加密条目".into());
        }
        let attrs = entry.external_attributes();
        if entry.is_symlink() || (attrs >> 16) & 0o170000 == 0o120000 {
            return Err("扩展压缩包包含不安全的符号链接条目".into());
        }
        if matches!(header.version_made_by >> 8, 0 | 10 | 14) && attrs & 0x0400 != 0 {
            return Err("扩展压缩包包含不安全的重解析点条目".into());
        }
        let raw_name = &fields[..usize::from(header.file_name_length)];
        let name = std::str::from_utf8(raw_name).map_err(|_| "扩展压缩包包含非 UTF-8 文件名")?;
        let (name, is_dir) = validate_zip_entry_path(name)?;
        if raw_name != entry.name_raw()
            || entry.enclosed_name().is_none()
            || name.eq_ignore_ascii_case(".archive-stamp")
        {
            return Err(format!("扩展压缩包包含非法条目路径：{name}"));
        }
        has_manifest |= !is_dir && name == "manifest.json";

        // Count implicit parent directories as well as explicitly listed entries.
        for path in Path::new(name)
            .ancestors()
            .take_while(|p| !p.as_os_str().is_empty())
        {
            paths.insert(normalize_entry_name(path.as_os_str()));
            if paths.len() > MAX_EXTENSION_ENTRIES {
                return Err("解压目录文件数量超出安全上限".into());
            }
        }
        total = total.saturating_add(entry.size());
        if total > MAX_EXTENSION_UNCOMPRESSED_BYTES {
            return Err("扩展压缩包解压后总大小超出安全上限".into());
        }
    }
    if !directory.is_empty() {
        return Err("扩展压缩包中央目录长度不匹配".into());
    }
    if !has_manifest {
        return Err("扩展压缩包缺少根目录 manifest.json".into());
    }
    archive.validate_header_consistency().map_err(zip_error)?;
    Ok(archive)
}

fn zip_error(error: zip::result::ZipError) -> String {
    if matches!(&error, zip::result::ZipError::InvalidArchive(message) if message.contains("encryption flag mismatch"))
    {
        return "扩展压缩包本地文件头不支持加密条目".into();
    }
    format!("扩展压缩包格式无效或不受支持：{error}")
}

pub(super) fn archive_fingerprint(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("v1:{}:{hash:016x}", bytes.len())
}

pub(super) fn unpack_chromium_extension_archive(
    zip_path: &Path,
    dest_dir: &Path,
    expected_version: &str,
) -> Result<(), String> {
    let bytes = read_extension_zip(zip_path)?;
    let mut archive = validate_extension_zip_entries(&bytes)?;
    let stamp = archive_fingerprint(&bytes);
    let stamp_file = dest_dir.join(".archive-stamp");
    ensure_safe_publish_dest(dest_dir)?;
    if std::fs::symlink_metadata(&stamp_file)
        .is_ok_and(|meta| meta.is_file() && !is_symlink_or_reparse_point(&meta))
        && std::fs::read_to_string(&stamp_file)
            .ok()
            .is_some_and(|existing| existing.trim() == stamp)
        && verify_extracted_tree(dest_dir).is_ok()
        && is_valid_chromium_manifest_dir(dest_dir, expected_version)
    {
        return Ok(());
    }

    let parent = dest_dir
        .parent()
        .ok_or_else(|| "扩展解压目标目录无效".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("创建扩展解压目录失败 {}: {error}", parent.display()))?;

    let staging = tempfile::Builder::new()
        .prefix(".staging-chromium-")
        .tempdir_in(parent)
        .map_err(|error| format!("准备扩展临时解压目录失败: {error}"))?;
    extract_zip_archive(&mut archive, staging.path())?;
    if !is_valid_chromium_manifest_dir(staging.path(), expected_version) {
        return Err(format!(
            "解压后的 Chromium 扩展缺少匹配的 v{expected_version} manifest.json 或 popup.html"
        ));
    }
    ensure_safe_publish_dest(dest_dir)?;
    // Invalidate any previous stamp before publishing; overlay copies can fail partway through.
    let _ = std::fs::remove_file(&stamp_file);
    publish_extracted_directory(staging.path(), dest_dir)?;
    std::fs::File::create_new(&stamp_file)
        .and_then(|mut file| file.write_all(stamp.as_bytes()))
        .map_err(|error| format!("写入扩展解压标记失败: {error}"))?;
    Ok(())
}

pub(super) fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

pub(super) fn ensure_safe_publish_dest(dest_dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dest_dir) {
        Ok(meta) => {
            if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
                return Err(format!(
                    "扩展目标目录不是安全的普通目录，已拒绝发布：{}",
                    dest_dir.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "读取扩展目标目录元数据失败 {}: {error}",
            dest_dir.display()
        )),
    }
}

fn extract_zip_archive(archive: &mut ExtensionZip<'_>, dest_dir: &Path) -> Result<(), String> {
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_error)?;
        let relative = entry.enclosed_name().ok_or("扩展压缩包包含非法条目路径")?;
        let path = dest_dir.join(relative);
        let result = if entry.is_dir() {
            std::fs::create_dir_all(&path)
        } else {
            (|| -> std::io::Result<()> {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut output = std::fs::File::create_new(&path)?;
                let size = entry.size();
                // Read one byte past the declared size to detect oversized streams and check CRC.
                if std::io::copy(&mut entry.take(size + 1), &mut output)? != size {
                    return Err(std::io::Error::other("解压后的大小与 ZIP 目录不一致"));
                }
                Ok(())
            })()
        };
        result.map_err(|error| format!("自动解压浏览器扩展失败 {}: {error}", path.display()))?;
    }
    Ok(())
}

pub(super) fn verify_extracted_tree(root: &Path) -> Result<(), String> {
    let root_meta = std::fs::symlink_metadata(root)
        .map_err(|error| format!("读取解压目录元数据失败: {error}"))?;
    if is_symlink_or_reparse_point(&root_meta) || !root_meta.is_dir() {
        return Err("解压目标目录类型异常".into());
    }
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = pending.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| format!("遍历解压目录失败 {}: {error}", dir.display()))?;
        for entry_res in entries {
            let entry = entry_res.map_err(|error| format!("读取解压目录项失败: {error}"))?;
            visited += 1;
            if visited > MAX_EXTENSION_ENTRIES {
                return Err("解压目录文件数量超出安全上限".into());
            }
            let entry_path = entry.path();
            let entry_meta = std::fs::symlink_metadata(&entry_path)
                .map_err(|error| format!("读取解压文件类型失败: {error}"))?;
            if is_symlink_or_reparse_point(&entry_meta) {
                return Err("解压目录包含不安全的符号链接".into());
            }
            if entry_meta.is_dir() {
                pending.push(entry_path);
            } else if !entry_meta.is_file() {
                return Err("解压目录包含不支持的特殊文件".into());
            }
        }
    }
    Ok(())
}

pub(super) fn normalize_entry_name(name: &OsStr) -> OsString {
    #[cfg(windows)]
    {
        match name.to_str() {
            Some(text) => OsString::from(text.to_lowercase()),
            None => name.to_os_string(),
        }
    }
    #[cfg(not(windows))]
    {
        name.to_os_string()
    }
}

pub(super) fn prune_stale_entry(path: &Path, errors: &mut Vec<String>) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            errors.push(format!("{} ({error})", path.display()));
            return;
        }
    };
    if is_symlink_or_reparse_point(&meta) {
        // Remove the link/junction entry itself without descending into its target.
        let remove_res = if cfg!(windows) && meta.is_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        if let Err(error) = remove_res {
            errors.push(format!("{} ({error})", path.display()));
        }
        return;
    }
    if meta.is_dir() {
        if std::fs::remove_dir_all(path).is_ok() {
            return;
        }
        // Best-effort cleanup of unlocked entries inside a partially locked stale directory.
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                prune_stale_entry(&entry.path(), errors);
            }
        }
        if let Err(error) = std::fs::remove_dir(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                errors.push(format!("{} ({error})", path.display()));
            }
        }
        return;
    }
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            errors.push(format!("{} ({error})", path.display()));
        }
    }
}

pub(super) fn publish_extracted_directory(
    staging_dir: &Path,
    dest_dir: &Path,
) -> Result<(), String> {
    ensure_safe_publish_dest(dest_dir)?;
    if dest_dir.exists() {
        let _ = std::fs::remove_dir_all(dest_dir);
    }
    if !dest_dir.exists() && std::fs::rename(staging_dir, dest_dir).is_ok() {
        return Ok(());
    }
    // Fallback when Explorer or the browser holds an open directory handle on `dest_dir`.
    sync_directory_contents(staging_dir, dest_dir)
}

pub(super) fn sync_directory_contents(src: &Path, dst: &Path) -> Result<(), String> {
    let mut prune_errors = Vec::new();
    sync_directory_contents_inner(src, dst, &mut prune_errors)?;
    if !prune_errors.is_empty() {
        return Err(format!(
            "清理过期扩展文件失败（部分文件可能正被占用）：{}",
            prune_errors.join("；")
        ));
    }
    Ok(())
}

pub(super) fn sync_directory_contents_inner(
    src: &Path,
    dst: &Path,
    prune_errors: &mut Vec<String>,
) -> Result<(), String> {
    ensure_safe_publish_dest(dst)?;
    std::fs::create_dir_all(dst)
        .map_err(|error| format!("创建扩展目录失败 {}: {error}", dst.display()))?;
    ensure_safe_publish_dest(dst)?;

    let mut staged_entries = Vec::new();
    let mut expected_names = HashSet::new();
    let entries = std::fs::read_dir(src)
        .map_err(|error| format!("读取临时扩展目录失败 {}: {error}", src.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|error| format!("读取扩展条目失败: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("读取扩展条目类型失败: {error}"))?;
        let name = entry.file_name();
        expected_names.insert(normalize_entry_name(&name));
        staged_entries.push((name, entry.path(), file_type));
    }

    let existing_entries = std::fs::read_dir(dst)
        .map_err(|error| format!("读取现有扩展目录失败 {}: {error}", dst.display()))?;
    for existing_res in existing_entries {
        let existing = existing_res.map_err(|error| format!("读取现有扩展条目失败: {error}"))?;
        if !expected_names.contains(&normalize_entry_name(&existing.file_name())) {
            prune_stale_entry(&existing.path(), prune_errors);
        }
    }

    for (name, src_path, file_type) in staged_entries {
        let target = dst.join(&name);
        match std::fs::symlink_metadata(&target) {
            Ok(meta) => {
                if is_symlink_or_reparse_point(&meta) {
                    return Err(format!(
                        "扩展目标包含不安全的符号链接或重解析点，已拒绝覆盖：{}",
                        target.display()
                    ));
                }
                if file_type.is_dir() && !meta.is_dir() {
                    std::fs::remove_file(&target).map_err(|error| {
                        format!("清理冲突扩展文件失败 {}: {error}", target.display())
                    })?;
                } else if file_type.is_file() && meta.is_dir() {
                    std::fs::remove_dir_all(&target).map_err(|error| {
                        format!("清理冲突扩展目录失败 {}: {error}", target.display())
                    })?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "读取扩展目标条目元数据失败 {}: {error}",
                    target.display()
                ));
            }
        }
        if file_type.is_dir() {
            sync_directory_contents_inner(&src_path, &target, prune_errors)?;
        } else if file_type.is_file() {
            std::fs::copy(&src_path, &target)
                .map_err(|error| format!("更新扩展文件失败 {}: {error}", target.display()))?;
        }
    }
    Ok(())
}
