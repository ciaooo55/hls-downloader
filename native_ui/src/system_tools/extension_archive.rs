//! Extension archive.

use super::*;

pub(super) fn validate_extension_zip_file(zip_path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(zip_path)
        .map_err(|error| format!("无法读取扩展压缩包 {}: {error}", zip_path.display()))?;
    if !meta.is_file() {
        return Err("扩展压缩包路径不是普通文件".into());
    }
    if meta.len() < 22 || meta.len() > MAX_EXTENSION_ARCHIVE_BYTES {
        return Err("扩展压缩包大小异常，已拒绝读取".into());
    }
    let bytes = std::fs::read(zip_path)
        .map_err(|error| format!("读取扩展压缩包失败 {}: {error}", zip_path.display()))?;
    validate_extension_zip_entries(&bytes)?;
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

pub(super) fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

pub(super) fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Validates a ZIP archive's EOCD, Central Directory, and matching Local File Headers
/// before invoking any OS extraction tool, blocking Zip-Slip, dual-header spoofing,
/// symlinks/reparse points, encrypted entries, and decompression bombs.
pub(super) fn validate_extension_zip_entries(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 22 || bytes.len() as u64 > MAX_EXTENSION_ARCHIVE_BYTES {
        return Err("扩展压缩包格式无效或体积超限".into());
    }
    let min_eocd = bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    let mut scan = bytes.len() - 22;
    loop {
        if bytes.get(scan..scan + 4) == Some(&[0x50, 0x4b, 0x05, 0x06]) {
            if let Some(comment_len) = read_u16_le(bytes, scan + 20) {
                if scan + 22 + usize::from(comment_len) == bytes.len() {
                    eocd_pos = Some(scan);
                    break;
                }
            }
        }
        if scan <= min_eocd {
            break;
        }
        scan -= 1;
    }
    let eocd = eocd_pos.ok_or_else(|| "扩展压缩包缺少有效的 ZIP 目录尾记录".to_string())?;
    let disk_num = read_u16_le(bytes, eocd + 4).unwrap_or(1);
    let cd_disk = read_u16_le(bytes, eocd + 6).unwrap_or(1);
    let entries_on_disk = usize::from(read_u16_le(bytes, eocd + 8).unwrap_or(0));
    let total_entries = usize::from(read_u16_le(bytes, eocd + 10).unwrap_or(0));
    let cd_size = read_u32_le(bytes, eocd + 12).unwrap_or(u32::MAX) as usize;
    let cd_offset = read_u32_le(bytes, eocd + 16).unwrap_or(u32::MAX) as usize;
    if disk_num != 0
        || cd_disk != 0
        || entries_on_disk != total_entries
        || total_entries == 0
        || total_entries > MAX_EXTENSION_ENTRIES
        || total_entries == 0xFFFF
        || cd_size == u32::MAX as usize
        || cd_offset == u32::MAX as usize
    {
        return Err("扩展压缩包条目数量或分卷属性不受支持".into());
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|end| *end <= eocd)
        .ok_or_else(|| "扩展压缩包中央目录越界".to_string())?;

    let mut cursor = cd_offset;
    let mut total_uncompressed = 0u64;
    let mut has_manifest = false;
    for _ in 0..total_entries {
        if cursor.checked_add(46).is_none_or(|end| end > cd_end) {
            return Err("扩展压缩包中央目录已损坏".into());
        }
        if bytes.get(cursor..cursor + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
            return Err("扩展压缩包中央目录签名无效".into());
        }
        let version_made_by = read_u16_le(bytes, cursor + 4).unwrap_or(0);
        let flags = read_u16_le(bytes, cursor + 8).unwrap_or(0);
        if (flags & 0x0001) != 0 {
            return Err("扩展压缩包不支持加密条目".into());
        }
        let compressed_size = read_u32_le(bytes, cursor + 20).unwrap_or(u32::MAX);
        let uncompressed_size = read_u32_le(bytes, cursor + 24).unwrap_or(u32::MAX);
        if compressed_size == u32::MAX || uncompressed_size == u32::MAX {
            return Err("扩展压缩包不支持 ZIP64 条目".into());
        }
        total_uncompressed = total_uncompressed.saturating_add(u64::from(uncompressed_size));
        if total_uncompressed > MAX_EXTENSION_UNCOMPRESSED_BYTES {
            return Err("扩展压缩包解压后总大小超出安全上限".into());
        }
        let name_len = usize::from(read_u16_le(bytes, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16_le(bytes, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16_le(bytes, cursor + 32).unwrap_or(0));
        let disk_start = read_u16_le(bytes, cursor + 34).unwrap_or(1);
        if disk_start != 0 {
            return Err("扩展压缩包不支持分卷条目".into());
        }
        let external_attrs = read_u32_le(bytes, cursor + 38).unwrap_or(0);
        let local_offset = read_u32_le(bytes, cursor + 42).unwrap_or(u32::MAX) as usize;

        let creator_os = version_made_by >> 8;
        if ((external_attrs >> 16) & 0o170000) == 0o120000 {
            return Err("扩展压缩包包含不安全的符号链接条目".into());
        }
        if matches!(creator_os, 0 | 10 | 14) && (external_attrs & 0x0400) != 0 {
            return Err("扩展压缩包包含不安全的重解析点条目".into());
        }

        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "扩展压缩包文件名长度溢出".to_string())?;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|pos| pos.checked_add(comment_len))
            .filter(|pos| *pos <= cd_end)
            .ok_or_else(|| "扩展压缩包条目元数据越界".to_string())?;
        let name_bytes = bytes
            .get(name_start..name_end)
            .ok_or_else(|| "扩展压缩包文件名越界".to_string())?;
        let raw_name = std::str::from_utf8(name_bytes)
            .map_err(|_| "扩展压缩包包含非 UTF-8 文件名".to_string())?;
        let (clean_name, is_dir) = validate_zip_entry_path(raw_name)?;

        // Cross-check Local File Header flags and filename so streaming extractors see the identical entry.
        let local_name_start = local_offset
            .checked_add(30)
            .filter(|end| *end <= cd_offset)
            .ok_or_else(|| "扩展压缩包本地文件头越界".to_string())?;
        if bytes.get(local_offset..local_offset + 4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
            return Err("扩展压缩包本地文件头签名无效".into());
        }
        let local_flags = read_u16_le(bytes, local_offset + 6).unwrap_or(0x0001);
        if (local_flags & 0x0001) != 0 {
            return Err("扩展压缩包本地文件头不支持加密条目".into());
        }
        let local_name_len = usize::from(read_u16_le(bytes, local_offset + 26).unwrap_or(0));
        let local_name_end = local_name_start
            .checked_add(local_name_len)
            .filter(|end| *end <= cd_offset)
            .ok_or_else(|| "扩展压缩包本地文件名越界".to_string())?;
        if bytes.get(local_name_start..local_name_end) != Some(name_bytes) {
            return Err("扩展压缩包本地文件头与中央目录文件名不一致".into());
        }

        if !is_dir && clean_name == "manifest.json" {
            has_manifest = true;
        }
        cursor = next_cursor;
    }

    if cursor != cd_end {
        return Err("扩展压缩包中央目录长度不匹配".into());
    }
    if !has_manifest {
        return Err("扩展压缩包缺少根目录 manifest.json".into());
    }
    Ok(())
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
    let bytes = validate_extension_zip_file(zip_path)?;
    let stamp = archive_fingerprint(&bytes);
    let stamp_file = dest_dir.join(".archive-stamp");
    if std::fs::read_to_string(&stamp_file)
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

    static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = parent.join(format!(".staging-chromium-{}-{seq}", std::process::id()));
    if staging_dir.exists() {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }
    std::fs::create_dir_all(&staging_dir)
        .map_err(|error| format!("准备扩展临时解压目录失败: {error}"))?;

    let outcome = (|| -> Result<(), String> {
        extract_zip_archive(zip_path, &staging_dir)?;
        verify_extracted_tree(&staging_dir)?;
        if !is_valid_chromium_manifest_dir(&staging_dir, expected_version) {
            return Err(format!(
                "解压后的 Chromium 扩展缺少匹配的 v{expected_version} manifest.json 或 popup.html"
            ));
        }
        ensure_safe_publish_dest(dest_dir)?;
        // Invalidate any previous `.archive-stamp` before publishing so an interrupted
        // fallback copy can never leave a premature or stale stamp on a partial tree.
        let _ = std::fs::remove_file(&stamp_file);
        publish_extracted_directory(&staging_dir, dest_dir)?;
        verify_extracted_tree(dest_dir)?;
        if !is_valid_chromium_manifest_dir(dest_dir, expected_version) {
            return Err("扩展目录发布后校验未通过".into());
        }
        std::fs::write(&stamp_file, &stamp)
            .map_err(|error| format!("写入扩展解压标记失败: {error}"))?;
        Ok(())
    })();

    if staging_dir.exists() {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }
    outcome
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

pub(super) fn reset_extraction_staging_dir(dest_dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dest_dir) {
        Ok(meta) => {
            if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
                return Err("扩展临时解压目录类型异常，已拒绝清理".into());
            }
            std::fs::remove_dir_all(dest_dir)
                .map_err(|error| format!("清理残留的临时解压目录失败: {error}"))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("读取临时解压目录状态失败: {error}")),
    }
    std::fs::create_dir_all(dest_dir).map_err(|error| format!("重建扩展临时解压目录失败: {error}"))
}

pub(super) fn extract_zip_archive(zip_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let sys_root = system_root_dir();
    let system_tar = sys_root.join("System32").join("tar.exe");
    #[cfg(windows)]
    let powershell = sys_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    extract_zip_archive_with(
        zip_path,
        dest_dir,
        |zip, dest| {
            if !system_tar.is_file() {
                return false;
            }
            let mut command = std::process::Command::new(&system_tar);
            command.arg("-xf").arg(zip).arg("-C").arg(dest);
            configure_hidden_command(&mut command);
            command.output().is_ok_and(|output| output.status.success())
        },
        #[cfg(windows)]
        powershell.as_path(),
    )
}

pub(super) fn extract_zip_archive_with(
    zip_path: &Path,
    dest_dir: &Path,
    mut primary_extract: impl FnMut(&Path, &Path) -> bool,
    #[cfg(windows)] powershell: &Path,
) -> Result<(), String> {
    if primary_extract(zip_path, dest_dir) {
        return Ok(());
    }

    #[cfg(windows)]
    {
        if powershell.is_file() {
            // Clear any partial files written by a failed `tar.exe` attempt because
            // PowerShell 5.1 / .NET Framework `ZipFile::ExtractToDirectory` throws
            // `IOException` whenever a destination file already exists.
            reset_extraction_staging_dir(dest_dir)?;
            let mut command = std::process::Command::new(powershell);
            command
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    "Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::ExtractToDirectory($env:HLS_EXT_ZIP, $env:HLS_EXT_DEST)",
                ])
                .env("HLS_EXT_ZIP", zip_path)
                .env("HLS_EXT_DEST", dest_dir);
            configure_hidden_command(&mut command);
            let output = command
                .output()
                .map_err(|error| format!("调用系统解压组件失败: {error}"))?;
            if output.status.success() {
                return Ok(());
            }
            let detail = String::from_utf8_lossy(&output.stderr);
            return Err(format!("自动解压浏览器扩展失败：{}", detail.trim()));
        }
    }

    #[cfg(not(windows))]
    {
        reset_extraction_staging_dir(dest_dir)?;
        let mut command = std::process::Command::new("tar");
        command.arg("-xf").arg(zip_path).arg("-C").arg(dest_dir);
        configure_hidden_command(&mut command);
        if let Ok(output) = command.output() {
            if output.status.success() {
                return Ok(());
            }
        }
    }

    Err("未找到可用的系统 ZIP 解压工具（System32\\tar.exe）".into())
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
