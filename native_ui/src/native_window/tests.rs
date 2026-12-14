use super::{
    bottom_right_hud_position, bottom_right_toast_position, clamp_window_to_work_area,
    dwm_color_ref, format_geometry_properties, is_parked_window_rect, parse_geometry_properties,
    quns_is_fullscreen_or_busy, rect_covers_monitor, resolve_maximized_save_geometry,
    toast_top_clear_of, MonitorMetrics, SavedWindowGeometry,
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
    assert!(!is_parked_window_rect((0, 0, 520, 400)));
    assert!(is_parked_window_rect((100, 100, 100, 100)));
    assert!(!is_parked_window_rect((240, 160, 760, 560)));
    assert!(!is_parked_window_rect((-1600, 120, -1080, 520)));
}

#[test]
fn clamp_window_to_work_area_shifts_expanded_hud_above_taskbar_and_keeps_prewarm_offscreen() {
    let work = (0, 0, 1920, 1040);
    // ProgressWindow near bottom-right expanding from 140px to 392px shifts up cleanly.
    assert_eq!(
        clamp_window_to_work_area(work, (1500, 760), (380, 392)),
        ((1500, 648), (380, 392))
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

#[test]
fn toast_stacks_above_an_overlapping_hud_only_when_there_is_room() {
    let work = (0, 0, 1920, 1040);
    // 浮窗占着右下角：完成通知整体上移到它上方。
    assert_eq!(
        toast_top_clear_of(work, (1574, 868), (330, 156), (1560, 820, 1904, 1004), 16),
        648
    );
    // 浮窗被拖到别处，不重叠：位置不变。
    assert_eq!(
        toast_top_clear_of(work, (1574, 868), (330, 156), (100, 100, 444, 284), 16),
        868
    );
    // 上方放不下：保持原位，不把通知推出工作区。
    assert_eq!(
        toast_top_clear_of(
            (0, 0, 400, 300),
            (54, 128),
            (330, 156),
            (40, 60, 384, 264),
            16
        ),
        128
    );
}
