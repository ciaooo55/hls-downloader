use slint::Window;

#[cfg(windows)]
use slint::winit_030::{winit, CustomApplicationHandler, EventResult};

#[cfg(windows)]
thread_local! {
    static CREATING_MEDIA_PREVIEW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(windows)]
pub(crate) fn configure_window_attributes(
    attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    use winit::platform::windows::WindowAttributesExtWindows;
    if CREATING_MEDIA_PREVIEW.get() {
        attributes.with_active(false).with_skip_taskbar(true)
    } else {
        attributes
    }
}

pub fn create_media_preview() -> Result<crate::MediaPreviewWindow, slint::PlatformError> {
    // Winit's first show precedes its native-window future. Set passive creation
    // attributes before constructing the adapter, rather than after that show.
    #[cfg(windows)]
    CREATING_MEDIA_PREVIEW.set(true);
    let result = crate::MediaPreviewWindow::new();
    #[cfg(windows)]
    {
        use slint::{winit_030::WinitWindowAccessor, ComponentHandle};
        if let Ok(window) = &result {
            let _ = window.window().has_winit_window();
        }
        CREATING_MEDIA_PREVIEW.set(false);
    }
    result
}

#[cfg(windows)]
pub(crate) struct FullscreenDpiHandler;

#[cfg(windows)]
impl CustomApplicationHandler for FullscreenDpiHandler {
    fn window_event(
        &mut self,
        _event_loop: &winit::event_loop::ActiveEventLoop,
        _window_id: winit::window::WindowId,
        native: Option<&winit::window::Window>,
        window: Option<&Window>,
        event: &winit::event::WindowEvent,
    ) -> EventResult {
        if let (
            Some(native),
            Some(window),
            winit::event::WindowEvent::ScaleFactorChanged { scale_factor, .. },
        ) = (native, window, event)
        {
            if native.fullscreen().is_some() && std::env::var("SLINT_SCALE_FACTOR").is_err() {
                let size = native.inner_size();
                if size.width != 0 && size.height != 0 {
                    if let Err(error) = sync_fullscreen_dpi(
                        window,
                        *scale_factor as f32,
                        slint::PhysicalSize::new(size.width, size.height),
                    ) {
                        eprintln!("fullscreen DPI resize failed: {error}");
                    }
                }
            }
        }
        EventResult::Propagate
    }
}

#[cfg(windows)]
fn sync_fullscreen_dpi(
    window: &Window,
    scale_factor: f32,
    physical_size: slint::PhysicalSize,
) -> Result<(), slint::PlatformError> {
    use slint::platform::WindowEvent;

    // Winit keeps the fullscreen client size in physical pixels and may not emit Resized.
    window.try_dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor })?;
    window.try_dispatch_event(WindowEvent::Resized {
        size: physical_size.to_logical(scale_factor),
    })?;
    Ok(())
}

pub fn apply_theme<C: slint::ComponentHandle>(component: &C, dark: bool)
where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    let tokens = component.global::<crate::Tokens>();
    tokens.invoke_apply_theme(dark);
    apply_caption_theme(
        component.window(),
        dark,
        tokens.get_surface(),
        tokens.get_ink(),
        tokens.get_line(),
    );
}

pub fn apply_dialog_theme<C: slint::ComponentHandle>(component: &C, dark: bool)
where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    let tokens = component.global::<crate::Tokens>();
    tokens.invoke_apply_theme(dark);
    apply_caption_theme(
        component.window(),
        dark,
        tokens.get_canvas(),
        tokens.get_ink(),
        tokens.get_line(),
    );
}

pub fn apply_appearance<C: slint::ComponentHandle>(component: &C, dark: bool, reduce_motion: bool)
where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    component
        .global::<crate::Tokens>()
        .set_reduce_motion(reduce_motion);
    apply_theme(component, dark);
}

pub fn inherit_appearance<C: slint::ComponentHandle>(component: &C, parent: &crate::WorkbenchWindow)
where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    use slint::ComponentHandle;
    let tokens = parent.global::<crate::Tokens>();
    component
        .global::<crate::Tokens>()
        .set_reduce_motion(tokens.get_reduce_motion());
    apply_dialog_theme(component, tokens.get_dark());
}

#[cfg(any(windows, test))]
pub(crate) fn dwm_color_ref(color: slint::Color) -> u32 {
    u32::from(color.red()) | (u32::from(color.green()) << 8) | (u32::from(color.blue()) << 16)
}

#[cfg(windows)]
pub(crate) fn set_window_cloaked(handle: i64, cloaked: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
    let value: u32 = u32::from(cloaked);
    // SAFETY: `DWMWA_CLOAK` expects a 4-byte `BOOL` (`0` or `1`); `value` is an aligned 4-byte
    // stack integer matching `cbAttribute`, and invalid HWNDs fail harmlessly with an error `HRESULT`.
    let _ = unsafe {
        DwmSetWindowAttribute(
            handle as _,
            DWMWA_CLOAK as u32,
            std::ptr::from_ref(&value).cast(),
            std::mem::size_of_val(&value) as u32,
        )
    };
}

pub fn set_cloaked(window: &Window, cloaked: bool) {
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        set_window_cloaked(handle, cloaked);
    }
    #[cfg(not(windows))]
    let _ = (window, cloaked);
}

fn apply_caption_theme(
    window: &Window,
    dark: bool,
    background: slint::Color,
    text: slint::Color,
    border: slint::Color,
) {
    #[cfg(windows)]
    {
        use slint::winit_030::{winit::window::Theme, WinitWindowAccessor};
        window.with_winit_window(|native| {
            native.set_theme(Some(if dark { Theme::Dark } else { Theme::Light }));
        });
        if let Some(handle) = hwnd(window) {
            use windows_sys::Win32::Graphics::Dwm::{
                DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
                DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
            };
            // Windows 11 supports explicit caption/border colors and rounded corners
            // even when the application and system themes differ. Older Windows keeps defaults.
            for (attribute, value) in [
                (DWMWA_USE_IMMERSIVE_DARK_MODE, u32::from(dark)),
                (DWMWA_CAPTION_COLOR, dwm_color_ref(background)),
                (DWMWA_TEXT_COLOR, dwm_color_ref(text)),
                (DWMWA_BORDER_COLOR, dwm_color_ref(border)),
                (DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND as u32),
            ] {
                // SAFETY: Each listed DWM attribute expects a 4-byte `BOOL`, `COLORREF`, or
                // `DWM_WINDOW_CORNER_PREFERENCE` value; `value` is a 4-byte stack `u32` matching `cbAttribute`.
                let result = unsafe {
                    DwmSetWindowAttribute(
                        handle as _,
                        attribute as u32,
                        std::ptr::from_ref(&value).cast(),
                        std::mem::size_of_val(&value) as u32,
                    )
                };
                crate::trace(&format!("native caption dark={dark} attribute={attribute} value={value:#010x} hresult={result:#010x}"));
            }
            // Windows 10 only repaints the caption on the next activation change; force a frame
            // refresh on visible windows so switching themes does not leave a stale title bar.
            // Hidden windows get a fresh frame on show; refreshing them clears the client area
            // that the partial software renderer would not repaint.
            if window.is_visible() {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    SetWindowPos, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                    SWP_NOZORDER,
                };
                // SAFETY: `handle` is the live window handle for `window`; only the frame is refreshed.
                unsafe {
                    SetWindowPos(
                        handle as _,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                repaint_video_parent(window);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (window, dark, background, text, border);
}

pub fn initialize_app_id() {
    #[cfg(windows)]
    {
        // Launchers may be packaged apps; do not inherit their taskbar/UIA
        // identity for the downloader's own native windows.
        let identity: Vec<u16> = "HLSDownloader\0".encode_utf16().collect();
        // SAFETY: `identity` is a valid NUL-terminated UTF-16 string (`PCWSTR`) outliving the call.
        unsafe {
            windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
                identity.as_ptr(),
            );
        }
    }
}

pub fn hwnd(window: &Window) -> Option<i64> {
    #[cfg(windows)]
    {
        use slint::winit_030::{
            winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
            WinitWindowAccessor,
        };
        window
            .with_winit_window(|native| match native.window_handle().ok()?.as_raw() {
                RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as i64),
                _ => None,
            })
            .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

#[cfg(windows)]
pub(crate) fn repaint_video_parent(window: &Window) {
    use slint::private_unstable_api::re_exports::{LogicalPoint, LogicalRect, WindowInner};

    let size = window.size().to_logical(window.scale_factor());
    let region = LogicalRect::new(
        LogicalPoint::zero(),
        [size.width as _, size.height as _].into(),
    );
    // The previous frame may have been clipped by the Win32 video child.
    WindowInner::from_pub(window)
        .window_adapter()
        .renderer()
        .mark_dirty_region(region.into());
    window.request_redraw();
}

/// Lets the verified Core process hand the foreground to the Explorer or viewer window it
/// opens on the user's behalf; without this Windows leaves that window behind the workbench.
/// Only that PID is granted, never `ASFW_ANY`, so unrelated processes cannot steal focus.
pub fn allow_foreground_handoff() {
    #[cfg(windows)]
    if let Some(pid) = hls_client::verified_core_server_pid() {
        // SAFETY: `AllowSetForegroundWindow` takes a plain process id and has no pointer arguments.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
        }
    }
}

pub fn activate(window: &Window) {
    if let Some(handle) = hwnd(window) {
        hls_client::activate_window(handle);
    }
}

pub fn is_cursor_inside(window: &Window) -> bool {
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        use windows_sys::Win32::{
            Foundation::{HWND, POINT, RECT},
            UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect},
        };
        // SAFETY: `POINT` and `RECT` are plain integer `#[repr(C)]` structs; `cursor` and `rect`
        // are writable stack locations and `handle` is the live Win32 `HWND` for `window`.
        unsafe {
            let mut cursor = POINT { x: 0, y: 0 };
            let mut rect: RECT = std::mem::zeroed();
            if GetCursorPos(&mut cursor) != 0 && GetWindowRect(handle as HWND, &mut rect) != 0 {
                return cursor.x >= rect.left
                    && cursor.x < rect.right
                    && cursor.y >= rect.top
                    && cursor.y < rect.bottom;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = window;
    false
}

/// Returns `true` when `SHQueryUserNotificationState` reports a busy,
/// exclusive D3D fullscreen, or presentation session (`QUNS_BUSY = 2`,
/// `QUNS_RUNNING_D3D_FULL_SCREEN = 3`, `QUNS_PRESENTATION_MODE = 4`).
pub fn quns_is_fullscreen_or_busy(state: i32) -> bool {
    matches!(state, 2..=4)
}

/// Returns `true` when a foreground window's outer rect covers its monitor's
/// full bounds (borderless fullscreen video, game, or presentation).
pub fn rect_covers_monitor(
    window_rect: (i32, i32, i32, i32),
    monitor_rect: (i32, i32, i32, i32),
) -> bool {
    monitor_rect.2 > monitor_rect.0
        && monitor_rect.3 > monitor_rect.1
        && window_rect.0 <= monitor_rect.0
        && window_rect.1 <= monitor_rect.1
        && window_rect.2 >= monitor_rect.2
        && window_rect.3 >= monitor_rect.3
}

/// Returns `true` when an HWND is parked off-screen (e.g. `(-32000, -32000)`
/// prewarm/minimized) or unpositioned at `(0, 0)` / degenerate, meaning monitor
/// queries should follow the active cursor monitor rather than `(0, 0)`.
pub fn is_parked_window_rect(rect: (i32, i32, i32, i32)) -> bool {
    rect.2 <= rect.0
        || rect.3 <= rect.1
        || rect.0 <= -16_000
        || rect.1 <= -16_000
        || (rect.0 == 0 && rect.1 == 0)
}

/// Clamps both outer window size and `(x, y)` origin so the window stays fully
/// inside `work_area = (left, top, right, bottom)`. Intentionally parked
/// off-screen windows (`x <= -16000 || y <= -16000`) keep their off-screen origin.
pub fn clamp_window_to_work_area(
    work_area: (i32, i32, i32, i32),
    origin: (i32, i32),
    outer_size: (u32, u32),
) -> ((i32, i32), (u32, u32)) {
    let (left, top, right, bottom) = work_area;
    let area_width = (right - left).max(1) as u32;
    let area_height = (bottom - top).max(1) as u32;
    let width = outer_size.0.clamp(1, area_width);
    let height = outer_size.1.clamp(1, area_height);
    if origin.0 <= -16_000 || origin.1 <= -16_000 {
        return (origin, (width, height));
    }
    let max_x = (right - width as i32).max(left);
    let max_y = (bottom - height as i32).max(top);
    let x = origin.0.clamp(left, max_x);
    let y = origin.1.clamp(top, max_y);
    ((x, y), (width, height))
}

/// Detects whether the user is currently in a fullscreen game, video player, or
/// presentation so background download notifications avoid interrupting or
/// stealing focus.
pub fn is_foreground_fullscreen_or_busy() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "shell32")]
        extern "system" {
            fn SHQueryUserNotificationState(pquns: *mut i32) -> i32;
        }
        use windows_sys::Win32::{
            Foundation::RECT,
            Graphics::Gdi::{
                GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
            },
            UI::WindowsAndMessaging::{
                GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
                GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
            },
        };

        // SAFETY: `SHQueryUserNotificationState`, `GetForegroundWindow`, `GetWindowThreadProcessId`,
        // `GetClassNameW`, `GetWindowRect`, `MonitorFromWindow`, and `GetMonitorInfoW` receive valid
        // stack-allocated out-buffers (`MONITORINFO.cbSize` initialized to `size_of::<MONITORINFO>()`),
        // and all returned `HWND` / `HMONITOR` handles and buffer lengths are checked before use.
        unsafe {
            let mut state = 0_i32;
            if SHQueryUserNotificationState(&mut state) >= 0 && quns_is_fullscreen_or_busy(state) {
                return true;
            }
            let fg = GetForegroundWindow();
            if fg.is_null()
                || fg == GetDesktopWindow()
                || fg == GetShellWindow()
                || IsWindowVisible(fg) == 0
                || IsIconic(fg) != 0
            {
                return false;
            }
            let mut pid = 0_u32;
            GetWindowThreadProcessId(fg, &mut pid);
            if pid == std::process::id() {
                return false;
            }
            let mut class_buf = [0_u16; 64];
            let class_len = GetClassNameW(fg, class_buf.as_mut_ptr(), class_buf.len() as i32);
            if class_len > 0 {
                let len = (class_len as usize).min(class_buf.len());
                let class_name = String::from_utf16_lossy(&class_buf[..len]);
                if matches!(
                    class_name.as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
                ) {
                    return false;
                }
            }
            let mut win_rect: RECT = std::mem::zeroed();
            if GetWindowRect(fg, &mut win_rect) == 0 {
                return false;
            }
            let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
            if monitor.is_null() {
                return false;
            }
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return false;
            }
            rect_covers_monitor(
                (win_rect.left, win_rect.top, win_rect.right, win_rect.bottom),
                (
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right,
                    info.rcMonitor.bottom,
                ),
            )
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Resolves the physical usable work area `(left, top, right, bottom)` for a
/// window, falling back to the monitor under the mouse cursor when `handle` is
/// `None` or parked at `(-32000, -32000)` / `(0, 0)`.
pub fn work_area(handle: Option<i64>) -> Option<(i32, i32, i32, i32)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HWND, POINT, RECT},
            Graphics::Gdi::{
                GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO,
                MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
            },
            UI::WindowsAndMessaging::{
                GetCursorPos, GetWindowRect, SystemParametersInfoW, SPI_GETWORKAREA,
            },
        };

        // SAFETY: `GetWindowRect`, `MonitorFromWindow`, `GetCursorPos`, `MonitorFromPoint`,
        // `GetMonitorInfoW`, and `SystemParametersInfoW(SPI_GETWORKAREA, ...)` write only into
        // valid stack-allocated `RECT`, `POINT`, and `MONITORINFO` (`cbSize` initialized) structs;
        // passing a null `HWND` with `MONITOR_DEFAULTTOPRIMARY` is documented to return the primary monitor.
        unsafe {
            let monitor = handle
                .and_then(|raw| {
                    let hwnd = raw as HWND;
                    let mut rect: RECT = std::mem::zeroed();
                    if GetWindowRect(hwnd, &mut rect) != 0
                        && !is_parked_window_rect((rect.left, rect.top, rect.right, rect.bottom))
                    {
                        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                        (!mon.is_null()).then_some(mon)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    let mut cursor = POINT { x: 0, y: 0 };
                    if GetCursorPos(&mut cursor) != 0 {
                        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
                        (!mon.is_null()).then_some(mon)
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| {
                    MonitorFromWindow(std::ptr::null_mut(), MONITOR_DEFAULTTOPRIMARY)
                });

            if !monitor.is_null() {
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(monitor, &mut info) != 0
                    && info.rcWork.right > info.rcWork.left
                    && info.rcWork.bottom > info.rcWork.top
                {
                    return Some((
                        info.rcWork.left,
                        info.rcWork.top,
                        info.rcWork.right,
                        info.rcWork.bottom,
                    ));
                }
            }

            let mut work: RECT = std::mem::zeroed();
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, std::ptr::from_mut(&mut work).cast(), 0)
                != 0
                && work.right > work.left
                && work.bottom > work.top
            {
                return Some((work.left, work.top, work.right, work.bottom));
            }
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = handle;
        None
    }
}

/// Computes the top-left physical position for a bottom-right toast inside
/// `work_area = (left, top, right, bottom)` with physical `margin`.
/// Never pushes the window above `top` or left of `left`.
pub fn bottom_right_toast_position(
    work_area: (i32, i32, i32, i32),
    window_size: (i32, i32),
    margin: i32,
) -> (i32, i32) {
    let (left, top, right, bottom) = work_area;
    let (width, height) = window_size;
    let margin = margin.max(0);
    let x = (right - width - margin).max(left);
    let y = (bottom - height - margin).max(top);
    (x, y)
}

/// Reads a window long-pointer slot, clearing thread-local last error first so a
/// legitimate zero value is distinguished from Win32 failure (`GetLastError() != 0`).
#[cfg(windows)]
pub(crate) fn get_window_long_ptr(
    hwnd: windows_sys::Win32::Foundation::HWND,
    index: i32,
) -> Option<isize> {
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError},
        UI::WindowsAndMessaging::GetWindowLongPtrW,
    };
    // SAFETY: `SetLastError(0)` and `GetLastError()` access only thread-local Win32 error state,
    // and `GetWindowLongPtrW` validates `hwnd` and `index` before reading window metadata.
    unsafe {
        SetLastError(0);
        let value = GetWindowLongPtrW(hwnd, index);
        if value == 0 && GetLastError() != 0 {
            None
        } else {
            Some(value)
        }
    }
}

/// Writes a window style or owner long-pointer slot, clearing thread-local last error first
/// so a previous value of zero is not misclassified as failure.
#[cfg(windows)]
pub(crate) fn set_window_long_ptr(
    hwnd: windows_sys::Win32::Foundation::HWND,
    index: i32,
    new_value: isize,
) -> bool {
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError},
        UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_HWNDPARENT, GWL_EXSTYLE, GWL_STYLE},
    };
    debug_assert!(matches!(index, GWL_STYLE | GWL_EXSTYLE | GWLP_HWNDPARENT));
    // SAFETY: `SetLastError(0)` before `SetWindowLongPtrW` follows MSDN's required protocol to
    // distinguish a previous value of 0 from an error; callers only update style bitmasks or
    // top-level owner handles (`GWL_STYLE`, `GWL_EXSTYLE`, `GWLP_HWNDPARENT`), never `GWLP_WNDPROC`.
    unsafe {
        SetLastError(0);
        let previous = SetWindowLongPtrW(hwnd, index, new_value);
        previous != 0 || GetLastError() == 0
    }
}

/// Sets or clears `WS_EX_NOACTIVATE` on an already-created HWND.
pub fn set_no_activate(window: &Window, no_activate: bool) {
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, WS_EX_NOACTIVATE};
        let hwnd = handle as windows_sys::Win32::Foundation::HWND;
        if let Some(style) = get_window_long_ptr(hwnd, GWL_EXSTYLE) {
            let flag = WS_EX_NOACTIVATE as isize;
            let next = if no_activate {
                style | flag
            } else {
                style & !flag
            };
            if style != next {
                set_window_long_ptr(hwnd, GWL_EXSTYLE, next);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (window, no_activate);
}

/// Adds `WS_EX_NOACTIVATE` to an already-created HWND so showing or clicking the
/// toast never steals keyboard focus from active user applications.
pub fn mark_no_activate(window: &Window) {
    set_no_activate(window, true);
}

/// Places a toast window in the bottom-right corner above the taskbar with
/// `logical_margin` logical pixels of breathing room, keeping it topmost and
/// never stealing keyboard focus.
pub fn position_bottom_right_toast(window: &Window, logical_margin: f32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HWND, RECT},
            UI::WindowsAndMessaging::{
                GetWindowRect, IsWindowVisible, SetWindowPos, ShowWindow, HWND_TOPMOST,
                SWP_NOACTIVATE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
            },
        };
        let Some(handle) = hwnd(window) else {
            return false;
        };
        let Some(work) = work_area(Some(handle)) else {
            return false;
        };
        let hwnd = handle as HWND;
        // SAFETY: `RECT` is a plain integer `#[repr(C)]` struct valid when zero-initialized.
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: `hwnd` came from `window` on this GUI thread and `rect` is a writable stack `RECT`.
        let (width, height) = if unsafe { GetWindowRect(hwnd, &mut rect) } != 0
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            (rect.right - rect.left, rect.bottom - rect.top)
        } else {
            let size = window.size();
            (size.width as i32, size.height as i32)
        };
        let scale = window.scale_factor();
        let margin = (logical_margin.max(0.0)
            * if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            })
        .round() as i32;
        let (x, y) = bottom_right_toast_position(work, (width, height), margin);
        // SAFETY: `hwnd` is the live window handle for `window`; `SetWindowPos`, `IsWindowVisible`,
        // and `ShowWindow` use `SWP_NOACTIVATE` / `SW_SHOWNOACTIVATE` without pointer out-params.
        unsafe {
            let positioned =
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE) != 0;
            if window.is_visible() && IsWindowVisible(hwnd) == 0 {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            positioned
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (window, logical_margin);
        false
    }
}

/// Computes the top-left physical position for a bottom-right HUD window inside
/// `work_area = (left, top, right, bottom)` with physical `(margin_x, margin_y)`.
pub fn bottom_right_hud_position(
    work_area: (i32, i32, i32, i32),
    window_size: (i32, i32),
    margins: (i32, i32),
) -> (i32, i32) {
    let (left, top, right, bottom) = work_area;
    let (width, height) = window_size;
    let mx = margins.0.max(0);
    let my = margins.1.max(0);
    let x = (right - width - mx).max(left);
    let y = (bottom - height - my).max(top);
    (x, y)
}

/// Positions a floating HUD window near the bottom-right of the monitor work area
/// with `(logical_margin_x, logical_margin_y)` breathing room above the taskbar/toast
/// zone without stealing focus or resurrecting hidden windows.
pub fn position_bottom_right_hud(
    window: &Window,
    logical_margin_x: f32,
    logical_margin_y: f32,
) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HWND, RECT},
            UI::WindowsAndMessaging::{
                GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
            },
        };
        if !window.is_visible() {
            return false;
        }
        let Some(handle) = hwnd(window) else {
            return false;
        };
        let Some(work) = work_area(Some(handle)) else {
            return false;
        };
        let hwnd = handle as HWND;
        // SAFETY: `RECT` is a plain integer `#[repr(C)]` struct valid when zero-initialized.
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: `hwnd` came from `window` on this GUI thread and `rect` is a writable stack `RECT`.
        let (width, height) = if unsafe { GetWindowRect(hwnd, &mut rect) } != 0
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            (rect.right - rect.left, rect.bottom - rect.top)
        } else {
            let size = window.size();
            (size.width as i32, size.height as i32)
        };
        let scale = window.scale_factor();
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let mx = (logical_margin_x.max(0.0) * scale).round() as i32;
        let my = (logical_margin_y.max(0.0) * scale).round() as i32;
        let (x, y) = bottom_right_hud_position(work, (width, height), (mx, my));
        // SAFETY: `hwnd` is a live window handle; `SWP_NOZORDER` ignores `hWndInsertAfter` (`null_mut()`).
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (window, logical_margin_x, logical_margin_y);
        false
    }
}

/// Shows a popup or HUD window without stealing foreground focus: cloaks via DWM
/// before showing when an HWND already exists, applies `WS_EX_NOACTIVATE`,
/// positions/clamps inside the monitor work area, shows via `SW_SHOWNOACTIVATE`,
/// and uncloaks cleanly.
pub fn show_non_activating<C: slint::ComponentHandle + 'static>(
    component: &C,
    center: bool,
    topmost: bool,
) -> Result<(), slint::PlatformError>
where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    #[cfg(windows)]
    if let Some(handle) = hwnd(component.window()) {
        set_window_cloaked(handle, true);
        hls_client::hide_window_from_taskbar(handle);
        set_no_activate(component.window(), true);
    }
    component.show()?;
    #[cfg(windows)]
    {
        if let Some(handle) = hwnd(component.window()) {
            set_window_cloaked(handle, true);
            hls_client::hide_window_from_taskbar(handle);
            set_no_activate(component.window(), true);
        }
        let weak = component.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(component) = weak.upgrade() else {
                return;
            };
            use slint::winit_030::WinitWindowAccessor;
            if component.window().winit_window().await.is_err() {
                return;
            }
            if !component.window().is_visible() {
                if let Some(handle) = hwnd(component.window()) {
                    set_window_cloaked(handle, false);
                }
                return;
            }
            if let Some(handle) = hwnd(component.window()) {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                    SWP_NOZORDER, SW_SHOWNOACTIVATE,
                };
                set_window_cloaked(handle, true);
                let tokens = component.global::<crate::Tokens>();
                apply_caption_theme(
                    component.window(),
                    tokens.get_dark(),
                    tokens.get_surface(),
                    tokens.get_ink(),
                    tokens.get_line(),
                );
                hls_client::hide_window_from_taskbar(handle);
                set_no_activate(component.window(), true);
                fit_to_work_area(component.window());
                if center {
                    if let Some((left, top, right, bottom)) = work_area(Some(handle)) {
                        let size = component.window().size();
                        let w = size.width as i32;
                        let h = size.height as i32;
                        let x = left + ((right - left - w).max(0) / 2);
                        let y = top + ((bottom - top - h).max(0) / 2);
                        // SAFETY: `handle` is the live Win32 `HWND` for `component`; `HWND_TOPMOST`
                        // is used when `topmost` is set, and `SWP_NOZORDER` ignores `null_mut()` otherwise.
                        unsafe {
                            SetWindowPos(
                                handle as _,
                                if topmost {
                                    HWND_TOPMOST
                                } else {
                                    std::ptr::null_mut()
                                },
                                x,
                                y,
                                0,
                                0,
                                SWP_NOSIZE
                                    | SWP_NOACTIVATE
                                    | if topmost { 0 } else { SWP_NOZORDER },
                            );
                        }
                    } else {
                        hls_client::center_window(handle);
                    }
                } else if topmost {
                    // SAFETY: `handle` is the live Win32 `HWND` for `component`, promoted to `HWND_TOPMOST` without activation.
                    unsafe {
                        SetWindowPos(
                            handle as _,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                // SAFETY: `handle` is the live Win32 `HWND` for `component`, shown via `SW_SHOWNOACTIVATE`.
                unsafe {
                    ShowWindow(handle as _, SW_SHOWNOACTIVATE);
                }
                set_window_cloaked(handle, false);
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (center, topmost);
    Ok(())
}

/// Prepares a frameless notification toast: cloaks during setup, hides it from
/// the taskbar, marks it non-activating, clamps to the work area, and anchors it
/// in the bottom-right corner above the taskbar without ever stealing focus.
pub fn prepare_bottom_right_toast<C: slint::ComponentHandle + 'static>(
    component: &C,
    logical_margin: f32,
) where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    #[cfg(windows)]
    {
        if let Some(handle) = hwnd(component.window()) {
            set_window_cloaked(handle, true);
            hls_client::hide_window_from_taskbar(handle);
            mark_no_activate(component.window());
        }
        let weak = component.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(component) = weak.upgrade() else {
                return;
            };
            use slint::winit_030::WinitWindowAccessor;
            if component.window().winit_window().await.is_err() {
                return;
            }
            let handle = hwnd(component.window());
            if !component.window().is_visible() {
                if let Some(handle) = handle {
                    set_window_cloaked(handle, false);
                }
                return;
            }
            if let Some(handle) = handle {
                set_window_cloaked(handle, true);
            }
            let tokens = component.global::<crate::Tokens>();
            apply_caption_theme(
                component.window(),
                tokens.get_dark(),
                tokens.get_surface(),
                tokens.get_ink(),
                tokens.get_line(),
            );
            if let Some(handle) = handle {
                hls_client::hide_window_from_taskbar(handle);
            }
            mark_no_activate(component.window());
            fit_to_work_area(component.window());
            position_bottom_right_toast(component.window(), logical_margin);
            if let Some(handle) = handle {
                set_window_cloaked(handle, false);
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (component, logical_margin);
}

pub fn prepare_dialog<C: slint::ComponentHandle + 'static>(
    component: &C,
    center: bool,
    activate: bool,
    owner: Option<i64>,
) where
    for<'a> crate::Tokens<'a>: slint::Global<'a, C>,
{
    #[cfg(windows)]
    {
        let weak = component.as_weak();
        let _ = slint::spawn_local(async move {
            let Some(component) = weak.upgrade() else {
                return;
            };
            use slint::winit_030::WinitWindowAccessor;
            if component.window().winit_window().await.is_err() {
                return;
            }
            if !component.window().is_visible() {
                if let Some(handle) = hwnd(component.window()) {
                    set_window_cloaked(handle, false);
                }
                return;
            }
            // The HWND is created on show; initial form styling alone cannot theme its caption.
            let tokens = component.global::<crate::Tokens>();
            apply_caption_theme(
                component.window(),
                tokens.get_dark(),
                if owner.is_some() {
                    tokens.get_canvas()
                } else {
                    tokens.get_surface()
                },
                tokens.get_ink(),
                tokens.get_line(),
            );
            if let Some(handle) = hwnd(component.window()) {
                // Cloak during owner/style/position adjustments to prevent any visible show→hide→show flash.
                set_window_cloaked(handle, true);
                if let Some(owner) = owner {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        GetWindow, IsWindow, IsWindowVisible, SetWindowPos, ShowWindow,
                        GWLP_HWNDPARENT, GWL_EXSTYLE, GW_OWNER, SWP_FRAMECHANGED, SWP_NOACTIVATE,
                        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
                        WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
                    };
                    let hwnd = handle as windows_sys::Win32::Foundation::HWND;
                    let owner_hwnd = owner as windows_sys::Win32::Foundation::HWND;
                    if let Some(style) = get_window_long_ptr(hwnd, GWL_EXSTYLE) {
                        let next = style & !((WS_EX_APPWINDOW | WS_EX_TOOLWINDOW) as isize);
                        // SAFETY: `IsWindow`, `GetWindow`, `IsWindowVisible`, `ShowWindow`, and
                        // `SetWindowPos` validate handles internally; `owner_hwnd` is verified live
                        // and distinct from `hwnd` before updating `GWLP_HWNDPARENT`.
                        unsafe {
                            let valid_owner = owner_hwnd != hwnd && IsWindow(owner_hwnd) != 0;
                            let update_owner =
                                valid_owner && GetWindow(hwnd, GW_OWNER) != owner_hwnd;
                            if update_owner || style != next {
                                let visible = IsWindowVisible(hwnd) != 0;
                                if visible {
                                    ShowWindow(hwnd, SW_HIDE);
                                }
                                // Owned dialogs already share the main taskbar entry. TOOLWINDOW
                                // would also shrink their caption and close button.
                                if update_owner {
                                    set_window_long_ptr(hwnd, GWLP_HWNDPARENT, owner as isize);
                                }
                                if style != next {
                                    set_window_long_ptr(hwnd, GWL_EXSTYLE, next);
                                }
                                SetWindowPos(
                                    hwnd,
                                    std::ptr::null_mut(),
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_FRAMECHANGED
                                        | SWP_NOACTIVATE
                                        | SWP_NOMOVE
                                        | SWP_NOSIZE
                                        | SWP_NOZORDER,
                                );
                                if visible {
                                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                                }
                            }
                        }
                    }
                } else {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_STYLE, WS_CAPTION};
                    // Frameless handoff popups are transient. A standalone
                    // player keeps its normal caption and taskbar identity.
                    if get_window_long_ptr(handle as _, GWL_STYLE)
                        .is_some_and(|style| style & WS_CAPTION as isize == 0)
                    {
                        hls_client::hide_window_from_taskbar(handle);
                    }
                }
                fit_to_work_area(component.window());
                if center {
                    hls_client::center_window(handle);
                }
                set_window_cloaked(handle, false);
                if activate && component.window().is_visible() {
                    hls_client::activate_window(handle);
                }
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (component, center, activate, owner);
}

/// Anchor the preview above the timeline in screen pixels, respecting the parent's DPI.
pub fn position_media_preview(parent: &Window, preview: &Window, x: f32, y: f32) -> bool {
    if !parent.is_visible() {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::POINT,
            Graphics::Gdi::ClientToScreen,
            UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, GWLP_HWNDPARENT},
        };
        let (Some(owner), Some(popup)) = (hwnd(parent), hwnd(preview)) else {
            return false;
        };
        let mut origin = POINT { x: 0, y: 0 };
        // SAFETY: both handles belong to live Slint windows. The preview never takes focus.
        unsafe {
            if IsIconic(owner as _) != 0 || GetForegroundWindow() != owner as _ {
                return false;
            }
            if ClientToScreen(owner as _, &mut origin) == 0 {
                return false;
            }
            set_window_long_ptr(popup as _, GWLP_HWNDPARENT, owner as isize);
        }
        let scale = parent.scale_factor();
        let size = preview.size();
        let px = origin.x + (x * scale) as i32 - size.width as i32 / 2;
        let py = origin.y + (y * scale) as i32 - size.height as i32;
        let (px, py) = work_area(Some(owner))
            .map(|work| clamp_window_to_work_area(work, (px, py), (size.width, size.height)).0)
            .unwrap_or((px, py));
        preview.set_position(slint::PhysicalPosition::new(px, py));
    }
    #[cfg(not(windows))]
    {
        let origin = parent.position();
        let scale = parent.scale_factor();
        let size = preview.size();
        preview.set_position(slint::PhysicalPosition::new(
            origin.x + (x * scale) as i32 - size.width as i32 / 2,
            origin.y + (y * scale) as i32 - size.height as i32,
        ));
    }
    true
}

pub fn set_window_logical_size(window: &Window, logical_width: f32, logical_height: f32) {
    window.set_size(slint::LogicalSize::new(logical_width, logical_height));
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        use slint::winit_030::{winit::dpi::PhysicalSize, WinitWindowAccessor};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
        };
        let scale = window.scale_factor();
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let inner_width = (logical_width * scale).round().max(1.0) as u32;
        let inner_height = (logical_height * scale).round().max(1.0) as u32;
        let border = window
            .with_winit_window(|native| {
                let _ = native.request_inner_size(PhysicalSize::new(inner_width, inner_height));
                let outer = native.outer_size();
                let inner = native.inner_size();
                (
                    outer.width.saturating_sub(inner.width),
                    outer.height.saturating_sub(inner.height),
                )
            })
            .unwrap_or_default();
        // SAFETY: `handle` is the live Win32 `HWND` for `window`; `SWP_NOZORDER` ignores `null_mut()`.
        unsafe {
            SetWindowPos(
                handle as _,
                std::ptr::null_mut(),
                0,
                0,
                inner_width.saturating_add(border.0) as i32,
                inner_height.saturating_add(border.1) as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

pub fn fit_to_work_area(window: &Window) {
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        use slint::winit_030::WinitWindowAccessor;
        use windows_sys::Win32::{
            Foundation::{HWND, RECT},
            UI::WindowsAndMessaging::{
                GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
            },
        };
        let Some(work) = work_area(Some(handle)) else {
            return;
        };
        let border = window
            .with_winit_window(|native| {
                let outer = native.outer_size();
                let inner = native.inner_size();
                (
                    outer.width.saturating_sub(inner.width),
                    outer.height.saturating_sub(inner.height),
                )
            })
            .unwrap_or_default();
        let size = window.size();
        let outer_width = size.width.saturating_add(border.0).max(1);
        let outer_height = size.height.saturating_add(border.1).max(1);
        let hwnd = handle as HWND;
        // SAFETY: `RECT` is a plain integer `#[repr(C)]` struct valid when zero-initialized.
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: `hwnd` is the live Win32 `HWND` for `window` and `rect` is a writable stack `RECT`.
        let origin = if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
            (rect.left, rect.top)
        } else {
            let pos = window.position();
            (pos.x, pos.y)
        };
        let ((clamped_x, clamped_y), (clamped_outer_w, clamped_outer_h)) =
            clamp_window_to_work_area(work, origin, (outer_width, outer_height));
        let width = clamped_outer_w.saturating_sub(border.0).max(1);
        let height = clamped_outer_h.saturating_sub(border.1).max(1);
        if width != size.width || height != size.height {
            window.set_size(slint::PhysicalSize::new(width, height));
        }
        if (clamped_x, clamped_y) != origin {
            // SAFETY: `hwnd` is a live `HWND`; `SWP_NOZORDER` ignores `null_mut()`.
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    clamped_x,
                    clamped_y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

pub fn ui_directory() -> std::path::PathBuf {
    let database = hls_client::default_v7_database_path();
    let data = database.parent().unwrap_or(std::path::Path::new("."));
    if std::env::var_os("HLS_V7_DATA_DIR").is_some_and(|value| !value.is_empty())
        || data
            .parent()
            .is_some_and(|root| root.join("portable").is_file())
    {
        data.join("ui")
    } else {
        std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| data.to_path_buf())
            .join("HLSDownloader")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SavedWindowGeometry {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

impl Default for SavedWindowGeometry {
    fn default() -> Self {
        Self {
            x: None,
            y: None,
            width: 1400,
            height: 820,
            maximized: false,
        }
    }
}

pub(crate) fn parse_geometry_properties(text: &str) -> SavedWindowGeometry {
    let mut geometry = SavedWindowGeometry::default();
    for line in text.lines() {
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let raw = raw.trim();
        match key.trim() {
            "x" => geometry.x = raw.parse::<i32>().ok(),
            "y" => geometry.y = raw.parse::<i32>().ok(),
            "width" => {
                if let Some(w) = raw.parse::<u32>().ok().filter(|w| *w >= 100) {
                    geometry.width = w;
                }
            }
            "height" => {
                if let Some(h) = raw.parse::<u32>().ok().filter(|h| *h >= 100) {
                    geometry.height = h;
                }
            }
            "maximized" => {
                geometry.maximized = matches!(raw, "1" | "true");
            }
            _ => {}
        }
    }
    geometry
}

pub(crate) fn format_geometry_properties(geometry: SavedWindowGeometry) -> String {
    let mut out = String::new();
    if let (Some(x), Some(y)) = (geometry.x, geometry.y) {
        out.push_str(&format!("x={x}\ny={y}\n"));
    }
    out.push_str(&format!(
        "width={}\nheight={}\nmaximized={}\n",
        geometry.width,
        geometry.height,
        u8::from(geometry.maximized)
    ));
    out
}

#[cfg(windows)]
fn install_dpi_work_area_guard(handle: i64) {
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;
    // SAFETY: `handle` is the live workbench HWND on the Slint UI thread.
    unsafe {
        SetWindowSubclass(handle as _, Some(dpi_work_area_subclass), 0, 0);
    }
}

#[cfg(windows)]
unsafe extern "system" fn dpi_work_area_subclass(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    id: usize,
    pending: usize,
) -> isize {
    use windows_sys::Win32::UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetWindowLongW, IsIconic, IsWindowVisible, IsZoomed, PostMessageW, GWL_STYLE,
            SIZE_RESTORED, WM_APP, WM_DPICHANGED, WM_NCDESTROY, WM_SHOWWINDOW, WM_SIZE,
        },
    };
    const WM_FIT_DPI_WORK_AREA: u32 = WM_APP + 1;

    // SAFETY: comctl32 calls this on the HWND's owning thread with the registered subclass ID.
    // Original messages are forwarded unchanged; the private message carries no pointers.
    unsafe {
        match message {
            WM_DPICHANGED => {
                SetWindowSubclass(hwnd, Some(dpi_work_area_subclass), id, 1);
                // Apply after Winit's DPI resize and any synchronous Win32 placement messages.
                PostMessageW(hwnd, WM_FIT_DPI_WORK_AREA, 0, 0);
            }
            WM_SIZE if pending != 0 && wparam == SIZE_RESTORED as usize => {
                PostMessageW(hwnd, WM_FIT_DPI_WORK_AREA, 0, 0);
            }
            WM_SHOWWINDOW if pending != 0 && wparam != 0 => {
                PostMessageW(hwnd, WM_FIT_DPI_WORK_AREA, 0, 0);
            }
            WM_FIT_DPI_WORK_AREA => {
                if pending != 0
                    && IsIconic(hwnd) == 0
                    && IsZoomed(hwnd) == 0
                    && IsWindowVisible(hwnd) != 0
                    && has_workbench_window_frame(GetWindowLongW(hwnd, GWL_STYLE) as u32)
                {
                    SetWindowSubclass(hwnd, Some(dpi_work_area_subclass), id, 0);
                    fit_restored_window_to_work_area(hwnd);
                }
                return 0;
            }
            WM_NCDESTROY => {
                RemoveWindowSubclass(hwnd, Some(dpi_work_area_subclass), id);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

#[cfg(windows)]
fn has_workbench_window_frame(style: u32) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
    // Winit strips these styles in fullscreen, including borderless mode where IsZoomed is false.
    style & WS_OVERLAPPEDWINDOW != 0
}

#[cfg(windows)]
fn fit_restored_window_to_work_area(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        },
        UI::WindowsAndMessaging::{GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER},
    };

    // SAFETY: the subclass received this live workbench HWND; the Win32 queries write to
    // zero-initialized stack structs with the expected layout and the monitor info size is set.
    let (rect, work) = unsafe {
        let mut rect: RECT = std::mem::zeroed();
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null()
            || GetMonitorInfoW(monitor, &mut info) == 0
            || GetWindowRect(hwnd, &mut rect) == 0
        {
            return;
        }
        (rect, info.rcWork)
    };
    let origin = (rect.left, rect.top);
    let size = (
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    );
    let (position, fitted_size) =
        clamp_window_to_work_area((work.left, work.top, work.right, work.bottom), origin, size);
    if (position, fitted_size) != (origin, size) {
        // SAFETY: the HWND is still live on this UI thread; SWP_NOZORDER ignores the null HWND.
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                position.0,
                position.1,
                fitted_size.0 as i32,
                fitted_size.1 as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

pub fn restore_geometry(window: &Window) {
    let text = std::fs::read_to_string(ui_directory().join("window-geometry.properties"))
        .unwrap_or_default();
    let saved = parse_geometry_properties(&text);
    let mut width = saved.width;
    let mut height = saved.height;
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        install_dpi_work_area_guard(handle);
        if let Some((left, top, right, bottom)) = work_area(Some(handle)) {
            let scale = window.scale_factor();
            let scale = if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            };
            use slint::winit_030::WinitWindowAccessor;
            let border = window
                .with_winit_window(|native| {
                    let outer = native.outer_size();
                    let inner = native.inner_size();
                    (
                        outer.width.saturating_sub(inner.width),
                        outer.height.saturating_sub(inner.height),
                    )
                })
                .unwrap_or_default();
            let area_width = (((right - left) as u32).saturating_sub(border.0) as f32 / scale)
                .floor()
                .max(1.0) as u32;
            let area_height = (((bottom - top) as u32).saturating_sub(border.1) as f32 / scale)
                .floor()
                .max(1.0) as u32;
            width = width.clamp(560.min(area_width), area_width);
            height = height.clamp(360.min(area_height), area_height);
            let outer_width = ((width as f32 * scale).round() as u32).saturating_add(border.0);
            let outer_height = ((height as f32 * scale).round() as u32).saturating_add(border.1);
            let target_origin = match (saved.x, saved.y) {
                (Some(x), Some(y)) if x > -16_000 && y > -16_000 => {
                    clamp_window_to_work_area(
                        (left, top, right, bottom),
                        (x, y),
                        (outer_width, outer_height),
                    )
                    .0
                }
                _ => (
                    left + ((area_width - width) as f32 * scale / 2.0) as i32,
                    top + ((area_height - height) as f32 * scale / 2.0) as i32,
                ),
            };
            set_window_logical_size(window, width as f32, height as f32);
            window.set_position(slint::PhysicalPosition::new(
                target_origin.0,
                target_origin.1,
            ));
            if saved.maximized {
                // SAFETY: `handle` is the live Win32 `HWND` for `window`, maximized via `SW_MAXIMIZE`.
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                        handle as _,
                        windows_sys::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE,
                    );
                }
            }
            return;
        }
    }
    window.set_size(slint::LogicalSize::new(width as f32, height as f32));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitorMetrics {
    pub monitor: (i32, i32, i32, i32),
    pub work: (i32, i32, i32, i32),
}

pub(crate) fn resolve_maximized_save_geometry(
    previous: SavedWindowGeometry,
    normal_workspace_rect: Option<(i32, i32, i32, i32)>,
    monitor_metrics: Option<MonitorMetrics>,
    border: (u32, u32),
    scale: f32,
) -> SavedWindowGeometry {
    let fallback = SavedWindowGeometry {
        maximized: true,
        ..previous
    };
    let Some((nl, nt, nr, nb)) = normal_workspace_rect else {
        return fallback;
    };
    if nr <= nl || nb <= nt || nl <= -16_000 || nt <= -16_000 {
        return fallback;
    }
    let (screen_left, screen_top, screen_right, screen_bottom) =
        if let Some(MonitorMetrics { monitor, work }) = monitor_metrics {
            let dx = work.0.saturating_sub(monitor.0);
            let dy = work.1.saturating_sub(monitor.1);
            let sl = nl.saturating_add(dx);
            let st = nt.saturating_add(dy);
            let sr = nr.saturating_add(dx);
            let sb = nb.saturating_add(dy);
            if monitor.2 > monitor.0
                && monitor.3 > monitor.1
                && (sr <= monitor.0 || sl >= monitor.2 || sb <= monitor.1 || st >= monitor.3)
            {
                return fallback;
            }
            (sl, st, sr, sb)
        } else {
            (nl, nt, nr, nb)
        };
    if screen_left <= -16_000
        || screen_top <= -16_000
        || screen_right <= screen_left
        || screen_bottom <= screen_top
    {
        return fallback;
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let outer_w = (i64::from(screen_right) - i64::from(screen_left)) as u64;
    let outer_h = (i64::from(screen_bottom) - i64::from(screen_top)) as u64;
    let inner_w = outer_w.saturating_sub(u64::from(border.0));
    let inner_h = outer_h.saturating_sub(u64::from(border.1));
    let logical_w = (inner_w as f64 / f64::from(scale)).round() as u32;
    let logical_h = (inner_h as f64 / f64::from(scale)).round() as u32;
    if !(300..=16_384).contains(&logical_w) || !(200..=16_384).contains(&logical_h) {
        return fallback;
    }
    SavedWindowGeometry {
        x: Some(screen_left),
        y: Some(screen_top),
        width: logical_w,
        height: logical_h,
        maximized: true,
    }
}

#[cfg(windows)]
fn normal_window_border_from_style(style: u32, ex_style: u32, scale: f32) -> Option<(u32, u32)> {
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{AdjustWindowRectEx, WS_MAXIMIZE, WS_MINIMIZE},
    };
    #[link(name = "user32")]
    extern "system" {
        fn AdjustWindowRectExForDpi(
            lp_rect: *mut RECT,
            dw_style: u32,
            b_menu: i32,
            dw_ex_style: u32,
            dpi: u32,
        ) -> i32;
    }
    let normal_style = style & !(WS_MAXIMIZE | WS_MINIMIZE);
    let dpi = if scale.is_finite() && scale > 0.0 {
        (scale * 96.0).round().clamp(96.0, 960.0) as u32
    } else {
        96
    };
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `rect` is a valid stack-allocated `RECT` initialized to zero; both Win32 functions
    // only compute frame deltas for `(normal_style, ex_style)` without accessing window state.
    let ok = unsafe { AdjustWindowRectExForDpi(&mut rect, normal_style, 0, ex_style, dpi) != 0 }
        || unsafe { AdjustWindowRectEx(&mut rect, normal_style, 0, ex_style) != 0 };
    if ok && rect.right >= rect.left && rect.bottom >= rect.top {
        Some((
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ))
    } else {
        None
    }
}

#[cfg(windows)]
fn normal_window_border(
    window: &Window,
    handle: windows_sys::Win32::Foundation::HWND,
    scale: f32,
) -> (u32, u32) {
    use slint::winit_030::WinitWindowAccessor;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GWL_STYLE};
    if let (Some(style), Some(ex_style)) = (
        get_window_long_ptr(handle, GWL_STYLE),
        get_window_long_ptr(handle, GWL_EXSTYLE),
    ) {
        if let Some(border) = normal_window_border_from_style(style as u32, ex_style as u32, scale)
        {
            return border;
        }
    }
    window
        .with_winit_window(|native| {
            let outer = native.outer_size();
            let inner = native.inner_size();
            (
                outer.width.saturating_sub(inner.width),
                outer.height.saturating_sub(inner.height),
            )
        })
        .unwrap_or_default()
}

pub fn save_geometry(window: &Window) {
    let directory = ui_directory();
    let path = directory.join("window-geometry.properties");
    #[cfg(windows)]
    if let Some(handle) = hwnd(window) {
        use windows_sys::Win32::{
            Foundation::{HWND, RECT},
            Graphics::Gdi::{
                GetMonitorInfoW, MonitorFromRect, MonitorFromWindow, MONITORINFO,
                MONITOR_DEFAULTTONEAREST,
            },
            UI::WindowsAndMessaging::{
                GetWindowPlacement, GetWindowRect, IsIconic, IsZoomed, WINDOWPLACEMENT,
            },
        };
        let hwnd_ptr = handle as HWND;
        // SAFETY: `IsIconic`, `IsZoomed`, `GetWindowPlacement`, `MonitorFromRect`,
        // `MonitorFromWindow`, `GetMonitorInfoW`, and `GetWindowRect` inspect `hwnd_ptr`
        // and write into valid stack-allocated structs (`WINDOWPLACEMENT.length` and
        // `MONITORINFO.cbSize` initialized).
        unsafe {
            if IsIconic(hwnd_ptr) != 0 {
                return;
            }
            let maximized = IsZoomed(hwnd_ptr) != 0;
            if maximized {
                let previous =
                    parse_geometry_properties(&std::fs::read_to_string(&path).unwrap_or_default());
                let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                let (normal_rect, monitor_metrics) =
                    if GetWindowPlacement(hwnd_ptr, &mut placement) != 0 {
                        let normal = placement.rcNormalPosition;
                        let mut monitor = MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST);
                        if monitor.is_null() {
                            monitor = MonitorFromWindow(hwnd_ptr, MONITOR_DEFAULTTONEAREST);
                        }
                        let metrics = if !monitor.is_null() {
                            let mut info: MONITORINFO = std::mem::zeroed();
                            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                            (GetMonitorInfoW(monitor, &mut info) != 0).then_some(MonitorMetrics {
                                monitor: (
                                    info.rcMonitor.left,
                                    info.rcMonitor.top,
                                    info.rcMonitor.right,
                                    info.rcMonitor.bottom,
                                ),
                                work: (
                                    info.rcWork.left,
                                    info.rcWork.top,
                                    info.rcWork.right,
                                    info.rcWork.bottom,
                                ),
                            })
                        } else {
                            None
                        };
                        (
                            Some((normal.left, normal.top, normal.right, normal.bottom)),
                            metrics,
                        )
                    } else {
                        (None, None)
                    };
                let scale = window.scale_factor();
                let border = normal_window_border(window, hwnd_ptr, scale);
                let geometry = resolve_maximized_save_geometry(
                    previous,
                    normal_rect,
                    monitor_metrics,
                    border,
                    scale,
                );
                if std::fs::create_dir_all(&directory).is_ok() {
                    let _ = std::fs::write(&path, format_geometry_properties(geometry));
                }
                return;
            }
            let size = window.size().to_logical(window.scale_factor());
            if !size.width.is_finite()
                || !size.height.is_finite()
                || size.width < 100.0
                || size.height < 100.0
            {
                return;
            }
            let mut rect: RECT = std::mem::zeroed();
            let (x, y) = if GetWindowRect(hwnd_ptr, &mut rect) != 0
                && !is_parked_window_rect((rect.left, rect.top, rect.right, rect.bottom))
            {
                (Some(rect.left), Some(rect.top))
            } else {
                (None, None)
            };
            let geometry = SavedWindowGeometry {
                x,
                y,
                width: size.width.round() as u32,
                height: size.height.round() as u32,
                maximized: false,
            };
            if std::fs::create_dir_all(&directory).is_ok() {
                let _ = std::fs::write(&path, format_geometry_properties(geometry));
            }
            return;
        }
    }
    let size = window.size().to_logical(window.scale_factor());
    if !size.width.is_finite()
        || !size.height.is_finite()
        || size.width < 100.0
        || size.height < 100.0
    {
        return;
    }
    if std::fs::create_dir_all(&directory).is_ok() {
        let _ = std::fs::write(
            &path,
            format_geometry_properties(SavedWindowGeometry {
                x: None,
                y: None,
                width: size.width.round() as u32,
                height: size.height.round() as u32,
                maximized: false,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        bottom_right_hud_position, bottom_right_toast_position, clamp_window_to_work_area,
        dwm_color_ref, format_geometry_properties, is_parked_window_rect,
        parse_geometry_properties, quns_is_fullscreen_or_busy, rect_covers_monitor,
        resolve_maximized_save_geometry, MonitorMetrics, SavedWindowGeometry,
    };

    #[test]
    fn dwm_color_ref_packs_rgb_in_win32_bgr_order() {
        assert_eq!(
            dwm_color_ref(slint::Color::from_rgb_u8(0x12, 0x34, 0x56)),
            0x0056_3412
        );
        assert_eq!(
            dwm_color_ref(slint::Color::from_rgb_u8(0xff, 0x00, 0x80)),
            0x0080_00ff
        );
    }

    #[test]
    fn fullscreen_and_parked_rect_predicates_classify_window_states() {
        assert!(!quns_is_fullscreen_or_busy(1)); // QUNS_NOT_PRESENT
        assert!(quns_is_fullscreen_or_busy(2)); // QUNS_BUSY
        assert!(quns_is_fullscreen_or_busy(3)); // QUNS_RUNNING_D3D_FULL_SCREEN
        assert!(quns_is_fullscreen_or_busy(4)); // QUNS_PRESENTATION_MODE
        assert!(!quns_is_fullscreen_or_busy(5)); // QUNS_ACCEPTS_NOTIFICATIONS

        assert!(rect_covers_monitor((0, 0, 1920, 1080), (0, 0, 1920, 1080)));
        assert!(rect_covers_monitor(
            (-1920, -8, 0, 1088),
            (-1920, 0, 0, 1080)
        ));
        assert!(!rect_covers_monitor((0, 0, 1920, 1040), (0, 0, 1920, 1080)));

        assert!(is_parked_window_rect((-32_000, -32_000, -31_480, -31_600)));
        assert!(is_parked_window_rect((0, 0, 520, 400)));
        assert!(is_parked_window_rect((100, 100, 100, 100)));
        assert!(!is_parked_window_rect((240, 160, 760, 560)));
        assert!(!is_parked_window_rect((-1600, 120, -1080, 520)));
    }

    #[test]
    fn clamp_window_to_work_area_shifts_expanded_hud_above_taskbar_and_keeps_prewarm_offscreen() {
        let work = (0, 0, 1920, 1040);
        // ProgressWindow near bottom-right expanding from 256px to 468px shifts up cleanly.
        assert_eq!(
            clamp_window_to_work_area(work, (1500, 760), (380, 468)),
            ((1500, 572), (380, 468))
        );
        // Window partially off left/top on secondary display clamps into work area.
        assert_eq!(
            clamp_window_to_work_area((-1920, 0, 0, 1040), (-2050, -40), (520, 400)),
            ((-1920, 0), (520, 400))
        );
        // Oversized window shrinks to fit work area and pins to top-left of work area.
        assert_eq!(
            clamp_window_to_work_area((100, 50, 500, 350), (200, 200), (800, 600)),
            ((100, 50), (400, 300))
        );
        // Off-screen prewarm at (-32000, -32000) must never be pulled onto the visible screen.
        assert_eq!(
            clamp_window_to_work_area(work, (-32_000, -32_000), (520, 400)),
            ((-32_000, -32_000), (520, 400))
        );
    }

    #[test]
    fn dpi_scaled_workbench_fits_the_monitor_work_area() {
        let work = (0, 0, 1920, 1040);
        let origin = (630, 255);
        assert_eq!(
            clamp_window_to_work_area(work, origin, (1240, 760)),
            (origin, (1240, 760))
        );
        assert_eq!(
            clamp_window_to_work_area(work, origin, (1550, 950)),
            ((370, 90), (1550, 950))
        );
        assert_eq!(
            clamp_window_to_work_area((-1280, 40, 0, 1024), (-1240, 60), (1550, 950)),
            ((-1280, 60), (1280, 950))
        );
    }

    #[cfg(windows)]
    #[test]
    fn dpi_fit_skips_the_borderless_fullscreen_workbench() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WS_CLIPSIBLINGS, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        let windowed_style = WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPSIBLINGS;
        let fullscreen_style = windowed_style & !WS_OVERLAPPEDWINDOW;
        assert!(super::has_workbench_window_frame(windowed_style));
        assert!(!super::has_workbench_window_frame(fullscreen_style));
    }

    #[cfg(windows)]
    #[test]
    fn fullscreen_dpi_change_keeps_viewport_matched_to_the_physical_buffer() {
        use slint::ComponentHandle;

        crate::offscreen::OffscreenPlatform::init_test();
        let workbench = crate::WorkbenchWindow::new().unwrap();
        workbench.show().unwrap();
        let window = workbench.window();
        window.set_fullscreen(true);
        let pixels = slint::PhysicalSize::new(1600, 1200);

        for (scale, logical_size) in [
            (1.0, (1600.0, 1200.0)),
            (1.25, (1280.0, 960.0)),
            (1.0, (1600.0, 1200.0)),
        ] {
            super::sync_fullscreen_dpi(window, scale, pixels).unwrap();
            slint::platform::update_timers_and_animations();
            assert_eq!(window.scale_factor(), scale);
            assert_eq!(
                (
                    workbench.get_viewport_width(),
                    workbench.get_viewport_height()
                ),
                logical_size
            );
        }
        workbench.hide().unwrap();
    }

    #[test]
    fn bottom_right_toast_anchors_above_taskbar_with_margin_and_clamps_small_screens() {
        // 1920x1080 with 40px taskbar (work area height 1040), 330x156 toast, 16px margin.
        assert_eq!(
            bottom_right_toast_position((0, 0, 1920, 1040), (330, 156), 16),
            (1574, 868)
        );
        // Secondary monitor with negative left coordinate and 150% DPI (24px physical margin).
        assert_eq!(
            bottom_right_toast_position((-1920, 0, 0, 1040), (495, 234), 24),
            (-519, 782)
        );
        // Very small work area clamps to top-left without pushing off-screen.
        assert_eq!(
            bottom_right_toast_position((100, 50, 300, 180), (330, 200), 16),
            (100, 50)
        );
        // Negative margin is treated as 0.
        assert_eq!(
            bottom_right_toast_position((0, 0, 1000, 600), (300, 150), -10),
            (700, 450)
        );
        assert_eq!(
            bottom_right_hud_position((0, 0, 1920, 1040), (380, 256), (16, 36)),
            (1524, 748)
        );
    }

    #[test]
    fn geometry_properties_roundtrip_normal_origin_size_and_maximized_flag() {
        let normal = SavedWindowGeometry {
            x: Some(180),
            y: Some(92),
            width: 1360,
            height: 800,
            maximized: false,
        };
        let encoded = format_geometry_properties(normal);
        assert_eq!(parse_geometry_properties(&encoded), normal);

        let mut maximized = parse_geometry_properties(&encoded);
        maximized.maximized = true;
        let max_encoded = format_geometry_properties(maximized);
        let restored = parse_geometry_properties(&max_encoded);
        assert!(restored.maximized);
        assert_eq!(restored.width, 1360);
        assert_eq!(restored.height, 800);
        assert_eq!(restored.x, Some(180));
        assert_eq!(restored.y, Some(92));

        // Legacy properties with only width/height fall back cleanly.
        assert_eq!(
            parse_geometry_properties("width=1280\nheight=720\n"),
            SavedWindowGeometry {
                x: None,
                y: None,
                width: 1280,
                height: 720,
                maximized: false,
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn window_long_ptr_helpers_distinguish_invalid_hwnd_zero_from_valid_zero() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GWL_STYLE};
        assert_eq!(
            super::get_window_long_ptr(std::ptr::null_mut(), GWL_STYLE),
            None
        );
        assert_eq!(
            super::get_window_long_ptr(std::ptr::null_mut(), GWL_EXSTYLE),
            None
        );
        assert!(!super::set_window_long_ptr(
            std::ptr::null_mut(),
            GWL_EXSTYLE,
            0
        ));
    }

    #[test]
    fn maximized_close_persists_latest_normal_rect_over_stale_disk_geometry_and_falls_back_when_invalid(
    ) {
        let dir =
            std::env::temp_dir().join(format!("hls-native-window-geometry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("window-geometry.properties");

        // 1. Previous session persisted normal layout A on disk.
        let layout_a = SavedWindowGeometry {
            x: Some(120),
            y: Some(80),
            width: 1200,
            height: 700,
            maximized: false,
        };
        std::fs::write(&file, format_geometry_properties(layout_a)).unwrap();
        let previous = parse_geometry_properties(&std::fs::read_to_string(&file).unwrap());
        assert_eq!(previous, layout_a);

        // 2. User moves/resizes normal window to layout B (logical 1480x880 at 150% DPI on a
        //    monitor with a 48px top taskbar, border 22x57), then maximizes and closes.
        //    Screen rect of B: x=300, y=168, outer_w = 1480*1.5 + 22 = 2242, outer_h = 880*1.5 + 57 = 1377.
        //    Workspace rect (`rcNormalPosition`) is shifted by -(work.top - mon.top) = -48.
        let monitor = (0, 0, 3840, 2160);
        let work_top_taskbar = (0, 48, 3840, 2160);
        let normal_workspace_b = (300, 120, 300 + 2242, 120 + 1377);
        let saved_b = resolve_maximized_save_geometry(
            previous,
            Some(normal_workspace_b),
            Some(MonitorMetrics {
                monitor,
                work: work_top_taskbar,
            }),
            (22, 57),
            1.5,
        );
        std::fs::write(&file, format_geometry_properties(saved_b)).unwrap();
        let persisted_b = parse_geometry_properties(&std::fs::read_to_string(&file).unwrap());
        assert_eq!(
            persisted_b,
            SavedWindowGeometry {
                x: Some(300),
                y: Some(168),
                width: 1480,
                height: 880,
                maximized: true,
            }
        );

        // 3. Secondary monitor on the left with a 60px left-docked taskbar preserves negative X
        //    correctly when converting workspace coordinates to virtual screen coordinates.
        let left_monitor = (-1920, 0, 0, 1080);
        let left_work = (-1860, 0, 0, 1080);
        let normal_left_workspace = (-1660, 100, -1660 + 1216, 100 + 739);
        let saved_left = resolve_maximized_save_geometry(
            persisted_b,
            Some(normal_left_workspace),
            Some(MonitorMetrics {
                monitor: left_monitor,
                work: left_work,
            }),
            (16, 39),
            1.0,
        );
        assert_eq!(
            saved_left,
            SavedWindowGeometry {
                x: Some(-1600),
                y: Some(100),
                width: 1200,
                height: 700,
                maximized: true,
            }
        );

        // 4. Missing, parked, degenerate, tiny, or completely off-monitor placement falls back to
        //    `previous` while keeping `maximized = true`.
        for invalid in [
            None,
            Some((-32_000, -32_000, -30_600, -31_200)),
            Some((200, 200, 200, 200)),
            Some((200, 200, 350, 300)),
            Some((40_000, 40_000, 41_400, 40_820)),
        ] {
            let fallback = resolve_maximized_save_geometry(
                layout_a,
                invalid,
                Some(MonitorMetrics {
                    monitor: (0, 0, 1920, 1080),
                    work: (0, 0, 1920, 1040),
                }),
                (16, 39),
                1.0,
            );
            assert_eq!(
                fallback,
                SavedWindowGeometry {
                    maximized: true,
                    ..layout_a
                },
                "invalid placement {invalid:?} should fall back to previous geometry"
            );
        }

        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{WS_MAXIMIZE, WS_OVERLAPPEDWINDOW};
            let normal_border = super::normal_window_border_from_style(WS_OVERLAPPEDWINDOW, 0, 1.0)
                .expect("AdjustWindowRectExForDpi should return normal border");
            let from_maximized_style =
                super::normal_window_border_from_style(WS_OVERLAPPEDWINDOW | WS_MAXIMIZE, 0, 1.0)
                    .expect("WS_MAXIMIZE must be stripped when computing normal border");
            assert_eq!(normal_border, from_maximized_style);
            assert!(normal_border.0 > 0 && normal_border.1 > 0);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
