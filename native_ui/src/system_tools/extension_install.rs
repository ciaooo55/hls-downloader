//! Extension install.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChromiumExtensionTarget {
    Directory(PathBuf),
    UnpackedArchive(PathBuf),
}

impl ChromiumExtensionTarget {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Directory(path) | Self::UnpackedArchive(path) => path,
        }
    }

    pub(super) fn was_auto_unpacked(&self) -> bool {
        matches!(self, Self::UnpackedArchive(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FirefoxExtensionTarget {
    Archive(PathBuf),
    Directory(PathBuf),
}

pub(crate) fn format_chromium_onboarding_details(
    unpacked_dir: &str,
    auto_unpacked: bool,
    copied: bool,
    browser_page: Option<&str>,
) -> String {
    let header = if auto_unpacked {
        "已自动解压随包 Chrome / Edge 扩展目录："
    } else {
        "已定位当前版本 Chrome / Edge 扩展目录："
    };
    let copy_hint = if copied {
        "（已复制到剪贴板，可在文件夹选择框直接粘贴）"
    } else {
        ""
    };
    let page_hint = browser_page.unwrap_or("edge://extensions 或 chrome://extensions");
    format!(
        "{header}\n{unpacked_dir} {copy_hint}\n\n安装步骤：\n1. 在浏览器打开扩展管理页（{page_hint}）\n2. 开启右上角或左下角的「开发者模式」\n3. 点击「加载解压缩的扩展程序」，选择上方已打开的扩展文件夹（若已安装旧版，点击扩展卡片上的「重新加载」即可）"
    )
}

pub(super) fn format_firefox_onboarding_details(
    target_path: &str,
    is_archive: bool,
    copied: bool,
    firefox_opened: bool,
) -> String {
    let header = if is_archive {
        "已定位随包 Firefox 扩展包（待 Mozilla 签名）："
    } else {
        "已定位当前版本 Firefox 扩展清单："
    };
    let copy_hint = if copied {
        "（路径已复制到剪贴板）"
    } else {
        ""
    };
    let launch_hint = if firefox_opened {
        format!("已尝试启动 Firefox 打开 {FIREFOX_DEBUGGING_URL}")
    } else {
        format!("请在 Firefox 地址栏输入并打开 {FIREFOX_DEBUGGING_URL}")
    };
    format!(
        "{header}\n{target_path} {copy_hint}\n\n加载步骤：\n1. {launch_hint}\n2. 点击「临时载入附加组件…（Load Temporary Add-on…）」，选择上方文件\n3. 说明：随包提供待 Mozilla 签名 ZIP 扩展包；标准版 Firefox 重启后需重新临时载入，Firefox Developer Edition / Nightly 或经签名后可持久安装"
    )
}

pub(super) fn local_app_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            hls_client::default_v7_database_path()
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
}

pub(super) fn sanitize_version_segment(version: &str) -> String {
    let cleaned: String = version
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() || is_windows_reserved_name(trimmed) {
        "current".into()
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub(super) fn is_valid_chromium_manifest_dir(root: &Path, expected_version: &str) -> bool {
    let Ok(text) = std::fs::read(root.join("manifest.json")) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return false;
    };
    let mv_ok = v
        .get("manifest_version")
        .is_none_or(|mv| mv.as_u64() == Some(3));
    let is_firefox_only = v.get("browser_specific_settings").is_some() && v.get("key").is_none();
    mv_ok
        && !is_firefox_only
        && v["version"].as_str() == Some(expected_version)
        && v["action"]["default_popup"].as_str() == Some("popup.html")
        && root.join("popup.html").is_file()
}

pub(super) fn is_valid_firefox_manifest_dir(root: &Path, expected_version: &str) -> bool {
    let Ok(text) = std::fs::read(root.join("manifest.json")) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return false;
    };
    v.get("manifest_version")
        .and_then(serde_json::Value::as_u64)
        == Some(3)
        && v["version"].as_str() == Some(expected_version)
        && v["browser_specific_settings"]["gecko"]["id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty())
}

pub(super) fn bundled_extension_archive_candidates(
    install_root: &Path,
    browser: &str,
    expected_version: &str,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let versioned_name = format!("HLSDownloader-{expected_version}-{browser}.zip");
    let plain_name = format!("{browser}.zip");
    for ancestor in install_root.ancestors().take(3) {
        let ext_dir = ancestor.join("extensions");
        candidates.push(ext_dir.join(&versioned_name));
        candidates.push(ext_dir.join(&plain_name));
    }
    candidates
}

pub(super) fn resolve_chromium_extension(
    install_root: Option<&Path>,
    local_app_data: Option<&Path>,
    current_dir: Option<&Path>,
    expected_version: &str,
) -> Result<ChromiumExtensionTarget, String> {
    let mut unpacked_candidates = Vec::new();
    if let Some(root) = install_root {
        for ancestor in root.ancestors().take(3) {
            unpacked_candidates.push(ancestor.join("extensions").join("Chromium"));
        }
    }
    if let Some(cwd) = current_dir {
        unpacked_candidates.push(cwd.join("extension/.output/chrome-mv3"));
    }
    if let Some(dir) = unpacked_candidates
        .into_iter()
        .find(|dir| is_valid_chromium_manifest_dir(dir, expected_version))
    {
        return Ok(ChromiumExtensionTarget::Directory(dir));
    }

    let archive = install_root
        .into_iter()
        .flat_map(|root| bundled_extension_archive_candidates(root, "Chromium", expected_version))
        .find(|candidate| candidate.is_file());

    let Some(zip_path) = archive else {
        return Err(format!(
            "未找到随包 Chrome / Edge 扩展包（HLSDownloader-{expected_version}-Chromium.zip）；请确认安装包完整，或在源码环境先构建 extension 目录。"
        ));
    };

    let Some(app_data) = local_app_data.filter(|path| !path.as_os_str().is_empty()) else {
        return Err("无法定位系统 LOCALAPPDATA 目录，无法自动解压浏览器扩展。".into());
    };

    let dest_dir = app_data
        .join("HLS Downloader")
        .join("extension-unpacked")
        .join(sanitize_version_segment(expected_version))
        .join("Chromium");
    unpack_chromium_extension_archive(&zip_path, &dest_dir, expected_version)?;
    Ok(ChromiumExtensionTarget::UnpackedArchive(dest_dir))
}

pub(super) fn locate_firefox_extension(
    install_root: Option<&Path>,
    current_dir: Option<&Path>,
    expected_version: &str,
) -> Result<FirefoxExtensionTarget, String> {
    if let Some(root) = install_root {
        for candidate in bundled_extension_archive_candidates(root, "Firefox", expected_version) {
            if candidate.is_file() {
                validate_extension_zip_entries(&read_extension_zip(&candidate)?)?;
                return Ok(FirefoxExtensionTarget::Archive(candidate));
            }
        }
        for ancestor in root.ancestors().take(3) {
            let unpacked = ancestor.join("extensions").join("Firefox");
            if is_valid_firefox_manifest_dir(&unpacked, expected_version) {
                return Ok(FirefoxExtensionTarget::Directory(unpacked));
            }
        }
    }
    if let Some(cwd) = current_dir {
        let dev_dir = cwd.join("extension/.output/firefox-mv3");
        if is_valid_firefox_manifest_dir(&dev_dir, expected_version) {
            return Ok(FirefoxExtensionTarget::Directory(dev_dir));
        }
    }
    Err(format!(
        "未找到随包 Firefox 扩展包（HLSDownloader-{expected_version}-Firefox.zip）；随包交付待 Mozilla 签名 ZIP 扩展包，请确认使用完整安装包或便携包。"
    ))
}
