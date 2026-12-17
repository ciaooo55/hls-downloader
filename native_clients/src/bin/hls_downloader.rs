#![cfg_attr(
    all(windows, not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]
#![cfg_attr(not(test), warn(clippy::undocumented_unsafe_blocks))]

use std::{
    env,
    path::Path,
    process::{Command, Stdio},
};

fn main() {
    if let Err(error) = launch() {
        if let Some(id) = hls_client::workbench_launch_id() {
            hls_client::report_workbench_launch(id, "main_failed");
        }
        #[cfg(windows)]
        if !env::args_os().any(|arg| arg == "--self-test") {
            use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
            let title: Vec<u16> = "HLS Downloader\0".encode_utf16().collect();
            let message: Vec<u16> = error
                .encode_utf16()
                .filter(|&unit| unit != 0)
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: `title` and `message` are valid NUL-terminated UTF-16 buffers with no
            // interior NULs that outlive the modal `MessageBoxW` call; null owner window is valid.
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    message.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn launch() -> Result<(), String> {
    let executable = env::current_exe().map_err(|e| e.to_string())?;
    let root = executable.parent().ok_or("无法确定安装目录")?;
    let packaged_resources = root.join("app/resources");
    let resources = if packaged_resources.is_dir() {
        packaged_resources
    } else {
        root.to_path_buf()
    };
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") {
        println!("HLS Downloader {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let presenter = verify_payload(&resources)?;
    if args.iter().any(|arg| arg == "--self-test") {
        return Ok(());
    }
    hls_client::clear_user_shutdown();
    #[cfg(windows)]
    {
        if try_spawn_unelevated_presenter(&presenter, &resources, &args) {
            return Ok(());
        }
    }
    let mut command = Command::new(&presenter);
    command
        .current_dir(&resources)
        .args(args)
        .arg("--workbench")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Ok(_) => Ok(()),
            Err(error) if error.raw_os_error() == Some(5) => {
                command.creation_flags(CREATE_NO_WINDOW);
                command
                    .spawn()
                    .map_err(|e| format!("无法启动原生界面：{e}"))?;
                Ok(())
            }
            Err(e) => Err(format!("无法启动原生界面：{e}")),
        }
    }
    #[cfg(not(windows))]
    {
        command
            .spawn()
            .map_err(|e| format!("无法启动原生界面：{e}"))?;
        Ok(())
    }
}

#[cfg(windows)]
fn quote_windows_arg(arg: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let raw: Vec<u16> = arg.encode_wide().collect();
    let needs_quotes = raw.is_empty()
        || raw
            .iter()
            .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t') || c == u16::from(b'"'));
    if !needs_quotes {
        return raw;
    }
    let mut out = Vec::with_capacity(raw.len() + 2);
    out.push(u16::from(b'"'));
    let mut backslashes = 0usize;
    for unit in raw {
        if unit == u16::from(b'\\') {
            backslashes += 1;
        } else if unit == u16::from(b'"') {
            for _ in 0..(backslashes * 2 + 1) {
                out.push(u16::from(b'\\'));
            }
            out.push(u16::from(b'"'));
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(u16::from(b'\\'));
            }
            backslashes = 0;
            out.push(unit);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push(u16::from(b'\\'));
    }
    out.push(u16::from(b'"'));
    out
}

#[cfg(windows)]
fn token_is_elevated(token: windows_sys::Win32::Foundation::HANDLE) -> Option<bool> {
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION};
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0u32;
    // SAFETY: `token` is a valid queryable token handle, `elevation` is a writable
    // `TOKEN_ELEVATION` struct of its exact size, and `returned` receives the written size.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    (ok != 0).then_some(elevation.TokenIsElevated != 0)
}

#[cfg(windows)]
fn try_spawn_unelevated_presenter(
    presenter: &Path,
    resources: &Path,
    args: &[std::ffi::OsString],
) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ADJUST_DEFAULT,
        TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessWithTokenW, GetCurrentProcess, OpenProcess, OpenProcessToken,
        CREATE_NO_WINDOW, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

    let mut self_token: HANDLE = null_mut();
    // SAFETY: `GetCurrentProcess` returns the pseudo-handle for this process and `self_token`
    // is a writable handle output slot.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token) } == 0 {
        return false;
    }
    let self_elevated = token_is_elevated(self_token).unwrap_or(false);
    // SAFETY: `self_token` was opened by `OpenProcessToken` above and is closed once.
    unsafe { CloseHandle(self_token) };
    if !self_elevated {
        return false;
    }

    // 提权启动（例如从提权安装向导点击启动或以管理员运行）时，借用桌面的未提权 Explorer 令牌拉起
    // 工作台，避免下载引擎以 High Integrity 创建命名管道导致浏览器 Native Host 拒绝访问及拖拽失效。
    // SAFETY: `GetShellWindow` takes no pointers and returns null when no interactive desktop shell exists.
    let shell_hwnd = unsafe { GetShellWindow() };
    if shell_hwnd.is_null() {
        return false;
    }
    let mut shell_pid = 0u32;
    // SAFETY: `shell_hwnd` is a non-null HWND returned by `GetShellWindow` and `shell_pid` is writable.
    unsafe { GetWindowThreadProcessId(shell_hwnd, &mut shell_pid) };
    if shell_pid == 0 {
        return false;
    }
    // SAFETY: `shell_pid` is a valid process ID; `OpenProcess` returns null on failure.
    let shell_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, shell_pid) };
    if shell_proc.is_null() {
        return false;
    }
    let mut shell_token: HANDLE = null_mut();
    // SAFETY: `shell_proc` is a valid process handle and `shell_token` is a writable output slot.
    let opened =
        unsafe { OpenProcessToken(shell_proc, TOKEN_DUPLICATE | TOKEN_QUERY, &mut shell_token) };
    // SAFETY: `shell_proc` was opened by `OpenProcess` above and is closed once.
    unsafe { CloseHandle(shell_proc) };
    if opened == 0 {
        return false;
    }
    let shell_elevated = token_is_elevated(shell_token).unwrap_or(true);
    if shell_elevated {
        // SAFETY: `shell_token` was opened by `OpenProcessToken` above and is closed once.
        unsafe { CloseHandle(shell_token) };
        return false;
    }
    let mut primary_token: HANDLE = null_mut();
    // SAFETY: `shell_token` is a valid token with `TOKEN_DUPLICATE`, security attributes are null,
    // and `primary_token` is a writable handle output slot.
    let dup_ok = unsafe {
        DuplicateTokenEx(
            shell_token,
            TOKEN_ASSIGN_PRIMARY
                | TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        )
    };
    // SAFETY: `shell_token` is no longer needed and is closed once.
    unsafe { CloseHandle(shell_token) };
    if dup_ok == 0 {
        return false;
    }

    let app_name: Vec<u16> = presenter
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let work_dir: Vec<u16> = resources
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut cmd_line = quote_windows_arg(presenter.as_os_str());
    for arg in args {
        cmd_line.push(u16::from(b' '));
        cmd_line.extend(quote_windows_arg(arg.as_os_str()));
    }
    cmd_line.push(u16::from(b' '));
    cmd_line.extend(quote_windows_arg(OsStr::new("--workbench")));
    cmd_line.push(0);

    // SAFETY: `STARTUPINFOW` and `PROCESS_INFORMATION` are plain Win32 C structs where
    // all-zero initialization is valid before setting `cb` and passing to `CreateProcessWithTokenW`.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    // SAFETY: `PROCESS_INFORMATION` is a plain Win32 output struct; all-zero is valid.
    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `primary_token` is a valid primary token; `app_name`, `cmd_line`, and `work_dir` are
    // NUL-terminated UTF-16 buffers (`cmd_line` is mutable as required by `CreateProcessWithTokenW`);
    // `startup` and `process_info` are properly initialized structs.
    let created = unsafe {
        CreateProcessWithTokenW(
            primary_token,
            0,
            app_name.as_ptr(),
            cmd_line.as_mut_ptr(),
            CREATE_NO_WINDOW,
            null(),
            work_dir.as_ptr(),
            &startup,
            &mut process_info,
        )
    };
    // SAFETY: `primary_token` was created by `DuplicateTokenEx` and is closed once.
    unsafe { CloseHandle(primary_token) };
    if created == 0 {
        return false;
    }
    // SAFETY: On success `CreateProcessWithTokenW` populates valid process/thread handles.
    unsafe {
        if !process_info.hThread.is_null() {
            CloseHandle(process_info.hThread);
        }
        if !process_info.hProcess.is_null() {
            CloseHandle(process_info.hProcess);
        }
    }
    true
}

fn verify_payload(resources: &Path) -> Result<std::path::PathBuf, String> {
    let presenter = ["HLSDownloaderPresenter.exe", "hls-downloader-presenter.exe"]
        .into_iter()
        .map(|name| resources.join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| "安装组件缺失：HLSDownloaderPresenter.exe，请修复安装".to_string())?;
    let engine_exists = ["HLSDownloaderEngine.exe", "hls-downloader-engine.exe"]
        .into_iter()
        .any(|name| resources.join(name).is_file());
    if !engine_exists {
        return Err("安装组件缺失：HLSDownloaderEngine.exe，请修复安装".to_string());
    }
    for name in [
        "HLSDownloaderNativeHost.exe",
        "HLSDownloaderUpdater.exe",
        "HLSDownloaderCli.exe",
    ] {
        if !resources.join(name).is_file() {
            return Err(format!("安装组件缺失：{name}，请修复安装"));
        }
    }
    Ok(presenter)
}
