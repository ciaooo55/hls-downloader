//! HKCU Run key so the v7 Core starts with Windows. User-scope only.

#[cfg(windows)]
use crate::win_reg::{registry_error, wide};

#[cfg(windows)]
const SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const NAME: &str = "HLSDownloader";

#[cfg(windows)]
fn quoted_executable(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::iter::once(u16::from(b'"'))
        .chain(path.as_os_str().encode_wide())
        .chain([u16::from(b'"'), 0])
        .collect()
}

#[cfg(windows)]
fn enable_startup() -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let value = quoted_executable(&exe);
    let subkey = wide(SUBKEY);
    let name = wide(NAME);
    let mut handle = null_mut();
    // SAFETY: `subkey` is a NUL-terminated UTF-16 buffer for a constant registry path,
    // optional security/class/disposition pointers are null, and `handle` is writable.
    let create = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut handle,
            null_mut(),
        )
    };
    if create != 0 {
        return Err(registry_error("打开开机启动注册表失败", create));
    }
    // SAFETY: `handle` is an open `HKEY` with `KEY_SET_VALUE` access, `name` and `value`
    // are NUL-terminated UTF-16 slices, and `size_of_val` passes the exact byte length
    // including the trailing UTF-16 NUL required by `REG_SZ`.
    let set = unsafe {
        RegSetValueExW(
            handle,
            name.as_ptr(),
            0,
            REG_SZ,
            value.as_ptr().cast(),
            std::mem::size_of_val(value.as_slice()) as u32,
        )
    };
    // SAFETY: `handle` was opened by `RegCreateKeyExW` above and is closed exactly once.
    unsafe { RegCloseKey(handle) };
    if set == 0 {
        Ok(())
    } else {
        Err(registry_error("写入开机启动失败", set))
    }
}

#[cfg(windows)]
fn disable_startup() -> Result<(), String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY_CURRENT_USER, KEY_SET_VALUE,
    };

    let subkey = wide(SUBKEY);
    let name = wide(NAME);
    let mut handle = null_mut();
    // SAFETY: `subkey` is a NUL-terminated UTF-16 buffer and `handle` is a writable `HKEY`
    // output slot.
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut handle,
        )
    };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if open != 0 {
        return Err(registry_error("打开开机启动注册表失败", open));
    }

    // SAFETY: `handle` is an open `HKEY` with `KEY_SET_VALUE` access and `name` is a
    // NUL-terminated UTF-16 value name.
    let delete = unsafe { RegDeleteValueW(handle, name.as_ptr()) };
    // SAFETY: `handle` was opened by `RegOpenKeyExW` above and is closed on all exit paths.
    unsafe {
        RegCloseKey(handle);
    }
    if delete == 0 || delete == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(registry_error("删除开机启动失败", delete))
    }
}

#[cfg(windows)]
fn read_startup_value() -> Result<Option<String>, String> {
    use std::os::windows::ffi::OsStringExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
        REG_EXPAND_SZ, REG_SZ,
    };

    let subkey = wide(SUBKEY);
    let name = wide(NAME);
    let mut handle = null_mut();
    // SAFETY: `subkey` is a NUL-terminated UTF-16 buffer and `handle` is a writable `HKEY` output slot.
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut handle,
        )
    };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if open != 0 {
        return Err(registry_error("读取开机启动注册表失败", open));
    }
    let mut value_type = 0u32;
    let mut byte_len = 0u32;
    // SAFETY: `handle` is open with `KEY_QUERY_VALUE`; querying size with null data buffer is valid.
    let probe = unsafe {
        RegQueryValueExW(
            handle,
            name.as_ptr(),
            null_mut(),
            &mut value_type,
            null_mut(),
            &mut byte_len,
        )
    };
    if probe == ERROR_FILE_NOT_FOUND {
        // SAFETY: `handle` was opened by `RegOpenKeyExW` and is closed once.
        unsafe { RegCloseKey(handle) };
        return Ok(None);
    }
    if probe != 0 {
        // SAFETY: `handle` was opened by `RegOpenKeyExW` and is closed once.
        unsafe { RegCloseKey(handle) };
        return Err(registry_error("读取开机启动注册表失败", probe));
    }
    if (value_type != REG_SZ && value_type != REG_EXPAND_SZ) || byte_len == 0 {
        // SAFETY: `handle` was opened by `RegOpenKeyExW` and is closed once.
        unsafe { RegCloseKey(handle) };
        return Ok(None);
    }
    let mut units = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut actual_bytes = (units.len() * 2) as u32;
    // SAFETY: `handle` is open with `KEY_QUERY_VALUE` and `units` has capacity `actual_bytes`.
    let read = unsafe {
        RegQueryValueExW(
            handle,
            name.as_ptr(),
            null_mut(),
            &mut value_type,
            units.as_mut_ptr().cast(),
            &mut actual_bytes,
        )
    };
    // SAFETY: `handle` was opened by `RegOpenKeyExW` and is closed once.
    unsafe { RegCloseKey(handle) };
    if read != 0 {
        return Err(registry_error("读取开机启动注册表失败", read));
    }
    let unit_len = (actual_bytes as usize / 2).min(units.len());
    let trimmed = &units[..unit_len];
    let end = trimmed
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(trimmed.len());
    Ok(Some(
        std::ffi::OsString::from_wide(&trimmed[..end])
            .to_string_lossy()
            .into_owned(),
    ))
}

fn startup_value_executable(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return &rest[..end];
        }
    }
    trimmed.split_whitespace().next().unwrap_or(trimmed)
}

fn normalize_windows_prefix(path: &str) -> String {
    let stripped = path.trim().strip_prefix(r"\\?\").unwrap_or(path.trim());
    stripped
        .replace('/', r"\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

pub(crate) fn startup_value_points_inside(raw_value: &str, install_root: &std::path::Path) -> bool {
    let target = normalize_windows_prefix(startup_value_executable(raw_value));
    let root = normalize_windows_prefix(&install_root.to_string_lossy());
    if target.is_empty() || root.is_empty() {
        return false;
    }
    target == root
        || target
            .strip_prefix(&root)
            .is_some_and(|rest| rest.starts_with('\\'))
}

fn install_root_for_engine(engine_exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let parent = engine_exe.parent()?;
    if parent
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("resources"))
    {
        if let Some(app) = parent.parent() {
            if app
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("app"))
            {
                if let Some(root) = app.parent() {
                    return Some(root.to_path_buf());
                }
            }
        }
    }
    Some(parent.to_path_buf())
}

pub fn reconcile_enabled() -> Result<(), String> {
    #[cfg(not(windows))]
    {
        Ok(())
    }
    #[cfg(windows)]
    {
        if cfg!(test) {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let expected = format!("\"{}\"", exe.to_string_lossy());
        if let Some(existing) = read_startup_value()? {
            if normalize_windows_prefix(startup_value_executable(&existing))
                == normalize_windows_prefix(&exe.to_string_lossy())
                && existing.trim() == expected
            {
                return Ok(());
            }
        }
        enable_startup()
    }
}

pub fn unregister_for_current_install() -> Result<(), String> {
    #[cfg(not(windows))]
    {
        Ok(())
    }
    #[cfg(windows)]
    {
        if cfg!(test) {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let Some(root) = install_root_for_engine(&exe) else {
            return Ok(());
        };
        let Some(existing) = read_startup_value()? else {
            return Ok(());
        };
        if startup_value_points_inside(&existing, &root) {
            disable_startup()?;
        }
        Ok(())
    }
}

pub fn apply(enabled: bool) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(())
    }
    #[cfg(windows)]
    {
        if cfg!(test) {
            return Ok(());
        }
        if enabled {
            enable_startup()
        } else {
            disable_startup()
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn startup_quotes_the_exact_windows_path() {
        use std::os::windows::ffi::OsStringExt;
        let mut units: Vec<_> = r"C:\Program Files\HLS\".encode_utf16().collect();
        units.push(0xd800);
        units.extend(".exe".encode_utf16());
        let path = std::ffi::OsString::from_wide(&units);
        let quoted = super::quoted_executable(std::path::Path::new(&path));
        assert_eq!(&quoted[1..quoted.len() - 2], &units);
        assert_eq!(quoted[0], u16::from(b'"'));
        assert_eq!(&quoted[quoted.len() - 2..], &[u16::from(b'"'), 0]);
    }

    #[test]
    fn startup_ownership_check_matches_only_current_install_root() {
        let root = std::path::Path::new(r"C:\Users\Demo\AppData\Local\HLSDownloader");
        assert!(super::startup_value_points_inside(
            r#""C:\Users\Demo\AppData\Local\HLSDownloader\app\resources\HLSDownloaderEngine.exe""#,
            root
        ));
        assert!(!super::startup_value_points_inside(
            r#""C:\Users\Demo\AppData\Local\HLSDownloader2\app\resources\HLSDownloaderEngine.exe""#,
            root
        ));
        assert!(!super::startup_value_points_inside(
            r#""D:\Other\HLSDownloaderEngine.exe""#,
            root
        ));
        assert_eq!(
            super::install_root_for_engine(std::path::Path::new(
                r"D:\Apps\HLS\app\resources\HLSDownloaderEngine.exe"
            )),
            Some(std::path::PathBuf::from(r"D:\Apps\HLS"))
        );
    }

    #[test]
    fn apply_is_noop_in_unit_tests() {
        super::apply(false).unwrap();
    }
}
