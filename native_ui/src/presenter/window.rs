//! Window.

use crate::*;

#[cfg(windows)]
pub(crate) fn ready_size(
    native: &slint::winit_030::winit::window::Window,
    window: &slint::Window,
) -> bool {
    let actual = native.inner_size();
    let rendered = window.size();
    actual.width > 0
        && actual.height > 0
        && actual.width == rendered.width
        && actual.height == rendered.height
}

pub(crate) fn round_native_window(window: &slint::Window) {
    #[cfg(windows)]
    {
        use slint::winit_030::{
            winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
            WinitWindowAccessor,
        };
        use windows_sys::Win32::{
            Foundation::RECT,
            Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
            Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn},
            UI::WindowsAndMessaging::{
                GetWindowRect, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
                SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION,
            },
        };
        let ready_to_repaint = window.with_winit_window(|native| {
            let Ok(handle) = native.window_handle() else {
                return false;
            };
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return false;
            };
            let hwnd = handle.hwnd.get() as _;
            // SAFETY: `hwnd` belongs to `native` on the current GUI thread. `SetWindowSubclass`
            // with fixed `(frameless_window_proc, 1)` updates in place if already installed and
            // unregisters itself on `WM_NCDESTROY`. For the Windows 10 fallback, `SetWindowRgn`
            // takes OS ownership of `region` when it returns non-zero (so `DeleteObject` MUST NOT
            // be called), whereas on `SetWindowRgn == 0` `DeleteObject(region)` frees the `HRGN`.
            unsafe {
                windows_sys::Win32::UI::Shell::SetWindowSubclass(
                    hwnd,
                    Some(frameless_window_proc),
                    1,
                    0,
                );
                if let Some(style) = native_window::get_window_long_ptr(hwnd, GWL_STYLE) {
                    if style & WS_CAPTION as isize != 0
                        && native_window::set_window_long_ptr(
                            hwnd,
                            GWL_STYLE,
                            style & !(WS_CAPTION as isize),
                        )
                    {
                        SetWindowPos(
                            hwnd,
                            std::ptr::null_mut(),
                            0,
                            0,
                            0,
                            0,
                            SWP_FRAMECHANGED
                                | SWP_NOMOVE
                                | SWP_NOSIZE
                                | SWP_NOZORDER
                                | SWP_NOACTIVATE,
                        );
                    }
                }
                // Windows 11：交给 DWM 画抗锯齿圆角、系统描边（颜色见 apply_caption_theme）和阴影；
                // hot.slint 的三个无边框窗口不再自画圆角边框。此时不能再设窗口区域，否则 DWM 圆角失效。
                let preference = DWMWCP_ROUND;
                let dwm_rounded = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    std::ptr::from_ref(&preference).cast(),
                    std::mem::size_of_val(&preference) as u32,
                ) >= 0;
                if dwm_rounded {
                    SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
                    return ready_size(native, window);
                }
                // Windows 10 没有 DWM 圆角：用窗口区域裁出同样 8 逻辑像素的圆角。
                let mut bounds: RECT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut bounds) == 0 {
                    return false;
                }
                let diameter = (2.0 * CARD_RADIUS * window.scale_factor()).round() as i32;
                let region = CreateRoundRectRgn(
                    0,
                    0,
                    bounds.right - bounds.left + 1,
                    bounds.bottom - bounds.top + 1,
                    diameter,
                    diameter,
                );
                if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
                    DeleteObject(region);
                }
            }
            ready_size(native, window)
        });
        if ready_to_repaint == Some(true) {
            // 隐藏后 Win32 画布会被清空，但 softbuffer 仍可能报告缓冲可复用。
            // 只在表面尺寸已同步后清缓存；首次高 DPI 创建时立即快照会使渲染缓冲越界。
            let _ = window.take_snapshot();
            window.request_redraw();
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

// 无边框浮窗先向下展开。记录为了避开任务栏而上移的距离，收起时还原。
pub(crate) fn resize_popup(window: &slint::Window, width: f32, height: f32, lift: i32) -> i32 {
    let pos = window.position();
    let origin = (pos.x, pos.y + lift);
    let scale = window.scale_factor();
    let size = slint::LogicalSize::new(width, height).to_physical(scale);
    let (target, size) = match native_window::hwnd(window)
        .and_then(|handle| native_window::work_area(Some(handle)))
    {
        Some(work) => {
            native_window::clamp_window_to_work_area(work, origin, (size.width, size.height))
        }
        None => (origin, (size.width, size.height)),
    };
    native_window::set_window_logical_size(window, size.0 as f32 / scale, size.1 as f32 / scale);
    if target != (pos.x, pos.y) {
        window.set_position(slint::PhysicalPosition::new(target.0, target.1));
    }
    round_native_window(window);
    window.request_redraw();
    (origin.1 - target.1).max(0)
}

pub(crate) fn move_window(window: &slint::Window, dx: f32, dy: f32) {
    let position = window.position();
    let scale = window.scale_factor();
    trace(&format!(
        "move window by {dx},{dy} from {},{}",
        position.x, position.y
    ));
    window.set_position(slint::PhysicalPosition::new(
        position.x + (dx * scale).round() as i32,
        position.y + (dy * scale).round() as i32,
    ));
}

pub(crate) fn correct_native_click_position(window: &slint::Window) {
    #[cfg(windows)]
    {
        use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        // Winit 跨窗口复用并合并鼠标位置。每个窗口立即派发移动，避免按钮坐标串窗，
        // 也避免事件排队时 GetCursorPos 已变成拖动终点，导致按下位置落在标题栏外。
        let cursor_position = std::cell::Cell::new(None::<slint::LogicalPosition>);
        let left_pressed = std::cell::Cell::new(false);
        window.on_winit_window_event(move |window, event| {
            if matches!(
                event,
                winit::event::WindowEvent::Resized(_)
                    | winit::event::WindowEvent::ScaleFactorChanged { .. }
            ) {
                round_native_window(window);
            }
            if let winit::event::WindowEvent::CursorMoved { position, .. } = event {
                let position = slint::LogicalPosition::new(
                    position.x as f32 / window.scale_factor(),
                    position.y as f32 / window.scale_factor(),
                );
                cursor_position.set(Some(position));
                let _ = window
                    .try_dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
                return EventResult::PreventDefault;
            }
            if matches!(event, winit::event::WindowEvent::CursorLeft { .. }) {
                if left_pressed.get() {
                    // 鼠标已捕获，离开窗口不代表取消拖动；Winit 的默认按下状态被拦截了。
                    return EventResult::PreventDefault;
                }
                cursor_position.set(None);
                return EventResult::Propagate;
            }
            if matches!(event, winit::event::WindowEvent::Focused(false)) {
                if left_pressed.replace(false) {
                    // SAFETY: `ReleaseCapture` takes no pointer arguments and releases mouse
                    // capture held by the calling GUI thread, if any.
                    unsafe {
                        ReleaseCapture();
                    }
                }
                cursor_position.set(None);
                return EventResult::Propagate;
            }
            let winit::event::WindowEvent::MouseInput {
                state,
                button: winit::event::MouseButton::Left,
                ..
            } = event
            else {
                return EventResult::Propagate;
            };
            let native_position = window
                .with_winit_window(|native| {
                    let RawWindowHandle::Win32(handle) = native.window_handle().ok()?.as_raw()
                    else {
                        return None;
                    };
                    let position = if let Some(position) = cursor_position.get() {
                        position
                    } else {
                        let mut point = POINT { x: 0, y: 0 };
                        // SAFETY: `point` is a writable stack `POINT`, and `handle.hwnd` is the
                        // live Win32 `HWND` borrowed from `native` on this GUI thread.
                        unsafe {
                            if GetCursorPos(&mut point) == 0
                                || ScreenToClient(handle.hwnd.get() as _, &mut point) == 0
                            {
                                return None;
                            }
                        }
                        slint::LogicalPosition::new(
                            point.x as f32 / window.scale_factor(),
                            point.y as f32 / window.scale_factor(),
                        )
                    };
                    Some((
                        handle.hwnd.get() as windows_sys::Win32::Foundation::HWND,
                        position,
                    ))
                })
                .flatten();
            let Some((hwnd, position)) = native_position else {
                return EventResult::Propagate;
            };
            if *state == winit::event::ElementState::Pressed {
                // 默认鼠标事件被下方拦截，需自行捕获才能在拖出窗口后继续收到移动和释放。
                // SAFETY: `hwnd` was obtained from `with_winit_window` on the current GUI thread.
                unsafe {
                    SetCapture(hwnd);
                }
                left_pressed.set(true);
                let _ = window
                    .try_dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
            }
            let button = slint::platform::PointerEventButton::Left;
            let event = if *state == winit::event::ElementState::Pressed {
                slint::platform::WindowEvent::PointerPressed { position, button }
            } else {
                slint::platform::WindowEvent::PointerReleased { position, button }
            };
            if *state == winit::event::ElementState::Released {
                // 先释放鼠标捕获，再派发点击，避免回调里打开系统文件夹模态窗时仍占着捕获。
                // SAFETY: `ReleaseCapture` takes no pointer arguments and releases mouse capture on this thread.
                unsafe {
                    ReleaseCapture();
                }
                left_pressed.set(false);
                cursor_position.set(None);
            }
            trace(&format!(
                "native left button: {state:?} at {},{}",
                position.x, position.y
            ));
            let _ = window.try_dispatch_event(event);
            if *state == winit::event::ElementState::Released {
                window.request_redraw();
            }
            EventResult::PreventDefault
        });
    }
    #[cfg(not(windows))]
    let _ = window;
}
