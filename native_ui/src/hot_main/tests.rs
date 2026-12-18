use super::{
    update_presenter_settings, PresenterRuntimeSettings, PresenterSettings, SettingsReload,
};
use hls_client::CorePipeResponse;

#[test]
fn confirm_validates_the_typed_filename_before_normalization() {
    use super::{confirmed_filename, target_check::TargetIssue};
    assert_eq!(confirmed_filename(" clip.mp4"), Ok("clip.mp4"));
    assert_eq!(
        confirmed_filename("clip.mp4 "),
        Err(TargetIssue::TrailingDot)
    );
    assert_eq!(
        confirmed_filename("clip.mp4\t"),
        Err(TargetIssue::InvalidName('\t'))
    );
    assert_eq!(confirmed_filename(" CON"), Err(TargetIssue::ReservedName));
}

fn settings_response(directory: &str) -> CorePipeResponse {
    serde_json::from_value(serde_json::json!({
        "type": "settings", "request_id": 1,
        "takeover_enabled": true, "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0,
        "download_dir": directory, "theme_mode": "dark",
        "progress_window_enabled": false, "complete_popup_enabled": false,
        "completion_sound_enabled": true, "reduce_motion": true
    }))
    .unwrap()
}

#[test]
fn settings_reload_reconnects_after_disconnect_and_delivers_consecutive_changes() {
    let now = std::time::Instant::now();
    let mut reload = SettingsReload {
        client: Some(false),
        last_request: now,
    };
    let mut connections = 0;
    for directory in ["first", "second"] {
        let response = reload
            .reload(
                now,
                || {
                    connections += 1;
                    Ok(true)
                },
                |connected| {
                    if *connected {
                        Ok(settings_response(directory))
                    } else {
                        Err("disconnected".into())
                    }
                },
            )
            .unwrap();
        assert_eq!(
            PresenterSettings::from_response(Some(&response)).download_dir,
            directory
        );
    }
    assert_eq!(connections, 1);
    let response = reload
        .reload(
            now + std::time::Duration::from_secs(121),
            || {
                connections += 1;
                Ok(true)
            },
            |_| Ok(settings_response("after idle")),
        )
        .unwrap();
    assert_eq!(connections, 2);
    assert_eq!(
        PresenterSettings::from_response(Some(&response)).download_dir,
        "after idle"
    );
}

#[test]
fn non_settings_responses_preserve_presenter_and_runtime_settings() {
    let initial = settings_response("kept");
    let mut presenter = PresenterSettings::from_response(Some(&initial));
    let mut runtime = PresenterRuntimeSettings::from_response(Some(&initial));
    let original = (presenter.clone(), runtime);
    let mut reload = SettingsReload {
        client: Some(()),
        last_request: std::time::Instant::now(),
    };
    for response in [
        CorePipeResponse::Error {
            request_id: Some(1),
            code: "unavailable".into(),
            message: "try later".into(),
        },
        CorePipeResponse::Events {
            request_id: 1,
            events: vec![],
        },
    ] {
        assert!(reload
            .reload(
                std::time::Instant::now(),
                || Ok(()),
                |_| Ok(response.clone())
            )
            .is_none());
        assert!(update_presenter_settings(&response, &mut presenter, &mut runtime).is_none());
        assert_eq!((&presenter, runtime), (&original.0, original.1));
    }
    assert!(
        update_presenter_settings(&settings_response("updated"), &mut presenter, &mut runtime)
            .is_some()
    );
    assert_eq!(presenter.download_dir, "updated");
}

use super::{
    build_segment_blocks, download_category, file_extension, format_connection_summary,
    format_request_details, format_resource_meta, safe_display_url, task_status_label,
    ActiveTaskHud, KnownTasks,
};
use hls_client::{ConnectionPart, CoreEvent, ResourceKind, ResourceOffer, TaskSnapshot};

// Test conveniences over the production entry points.
fn confirm_window_logical_size(work_area: (u32, u32), scale_factor: f32) -> Option<(f32, f32)> {
    super::confirm_window_logical_size_for(work_area, scale_factor, 468.0)
}

fn refresh_confirm_disk_space(item: &super::ConfirmWindow, expected_size: u64) {
    let dir = item.get_download_dir().to_string();
    let status = super::target_check::query_available_space(&dir)
        .map(|free_bytes| super::target_check::format_disk_space_status(free_bytes, expected_size));
    super::apply_confirm_disk_space_status(item, status);
}

fn find_duplicate_match<'a>(
    tasks: &'a [TaskSnapshot],
    task_variants: &std::collections::HashMap<String, super::VariantSelection>,
    offer: &ResourceOffer,
    target_dir: &str,
    target_filename: &str,
) -> Option<super::DuplicateMatch<'a>> {
    super::find_duplicate_match_with_remux(
        tasks,
        task_variants,
        offer,
        target_dir,
        target_filename,
        true,
    )
}

fn find_duplicate_task<'a>(
    tasks: &'a [TaskSnapshot],
    task_variants: &std::collections::HashMap<String, super::VariantSelection>,
    offer: &ResourceOffer,
) -> Option<&'a TaskSnapshot> {
    find_duplicate_match(tasks, task_variants, offer, "", "").map(|found| found.task)
}

fn spawn_offer_present_worker(
    execute: impl FnMut(super::OfferPresentJob) -> Option<super::OfferPresentOutcome> + Send + 'static,
    notify: impl FnMut(super::OfferPresentOutcome) -> bool + Send + 'static,
) -> std::sync::mpsc::Sender<super::OfferPresentJob> {
    let (tx, rx) = std::sync::mpsc::channel();
    super::spawn_offer_present_worker_with_rx(rx, execute, notify);
    tx
}

#[test]
fn task_status_labels_cover_core_states_and_preserve_unknown_values() {
    for (status, label) in [
        ("queued", "排队中"),
        ("downloading", "下载中"),
        ("recording", "录制中"),
        ("merging", "合并中"),
        ("checking", "校验中"),
        ("parsing", "解析中"),
        ("paused", "已暂停"),
        ("canceled", "已取消"),
        ("completed", "已完成"),
        ("done", "已完成"),
        ("failed", "失败"),
        ("error", "失败"),
        ("", ""),
        ("future_status", "future_status"),
    ] {
        assert_eq!(task_status_label(status), label, "{status}");
    }
}

#[test]
fn confirm_window_size_matches_work_area_height_at_each_dpi() {
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        for (logical_height, expected_height) in [
            (240.0_f32, 240.0),
            (320.0, 320.0),
            (360.0, 360.0),
            (400.0, 400.0),
            (468.0, 468.0),
            (816.0, 468.0),
        ] {
            let physical = ((960.0 * scale) as u32, (logical_height * scale) as u32);
            assert_eq!(
                confirm_window_logical_size(physical, scale),
                Some((520.0, expected_height)),
                "工作区={physical:?}，缩放={scale}"
            );
        }
    }
}

#[test]
fn confirm_window_size_keeps_preferred_size_when_it_fits() {
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        for (width, height) in [(520.0, 468.0), (960.0, 816.0), (1920.0, 1080.0)] {
            assert_eq!(
                confirm_window_logical_size(
                    ((width * scale) as u32, (height * scale) as u32),
                    scale,
                ),
                Some((520.0, 468.0))
            );
        }
    }
}

#[test]
fn confirm_window_size_clamps_both_axes_without_raising_the_work_area() {
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        assert_eq!(
            confirm_window_logical_size(((480.0 * scale) as u32, (320.0 * scale) as u32), scale),
            Some((480.0, 320.0))
        );
    }
    // 物理像素不能整除缩放时，也不能向上取整越过工作区。
    let (width, height) = confirm_window_logical_size((751, 479), 1.5).unwrap();
    assert!((width - 751.0 / 1.5).abs() < 0.001);
    assert!((height - 479.0 / 1.5).abs() < 0.001);
    assert!(width * 1.5 <= 751.001 && height * 1.5 <= 479.001);
}

#[test]
fn confirm_window_size_clamps_width_without_shrinking_fitting_height() {
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        assert_eq!(
            confirm_window_logical_size(((480.0 * scale) as u32, (816.0 * scale) as u32), scale),
            Some((480.0, 468.0)),
            "仅宽度受限，缩放={scale}"
        );
    }
}

#[test]
fn confirm_window_size_converts_physical_work_area_before_clamping() {
    // 直接给出物理工作区，防止把物理像素当成逻辑尺寸或重复应用 DPI。
    for (physical, scale, expected) in [
        ((750, 480), 1.5_f32, (500.0, 320.0)),
        ((960, 640), 2.0, (480.0, 320.0)),
        ((1600, 852), 1.5, (520.0, 468.0)),
        ((650, 450), 1.25, (520.0, 360.0)),
        ((1920, 1020), 1.25, (520.0, 468.0)),
    ] {
        assert_eq!(
            confirm_window_logical_size(physical, scale),
            Some(expected),
            "物理工作区={physical:?}，缩放={scale}"
        );
    }
}

#[test]
fn confirm_window_size_rejects_invalid_work_area_or_scale() {
    assert_eq!(confirm_window_logical_size((0, 584), 1.0), None);
    assert_eq!(confirm_window_logical_size((620, 0), 1.0), None);
    for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(confirm_window_logical_size((620, 584), scale), None);
    }
}

fn hud_snapshot(task_id: &str, status: &str) -> TaskSnapshot {
    TaskSnapshot {
        task_id: task_id.into(),
        status: status.into(),
        ..Default::default()
    }
}

#[test]
fn known_tasks_ignore_stale_command_response_events() {
    let mut known = KnownTasks::from_snapshot(Vec::new(), 10);
    let completed = hud_snapshot("a", "completed");
    let created = hud_snapshot("a", "queued");
    assert!(known.apply(
        60,
        &CoreEvent::TaskUpdated {
            snapshot: completed
        }
    ));
    // AcceptHandoff response delivered later on another thread.
    assert!(!known.apply(
        50,
        &CoreEvent::TaskCreated {
            snapshot: created.clone()
        }
    ));
    assert_eq!(known.tasks()[0].status, "completed");
    // Events covered by the snapshot are ignored.
    assert!(!known.apply(
        5,
        &CoreEvent::TaskCreated {
            snapshot: hud_snapshot("b", "queued")
        }
    ));
    // A delete is not undone by an older create, nor by a resync snapshot taken before it.
    assert!(known.apply(
        70,
        &CoreEvent::TaskDeleted {
            task_id: "a".into()
        }
    ));
    assert!(!known.apply(
        65,
        &CoreEvent::TaskCreated {
            snapshot: created.clone()
        }
    ));
    known.reset(vec![created], 68);
    assert!(known.tasks().is_empty());
    known.reset(vec![hud_snapshot("c", "queued")], 80);
    assert_eq!(known.tasks().len(), 1);
}

#[test]
fn progress_hud_primary_is_earliest_activated_and_stable_until_it_stops() {
    let mut hud = ActiveTaskHud::default();
    hud.observe(hud_snapshot("b-2", "downloading"));
    hud.observe(hud_snapshot("a-1", "downloading"));
    assert_eq!(hud.primary_task_id().as_deref(), Some("b-2"));
    hud.observe(hud_snapshot("a-1", "completed"));
    assert_eq!(hud.primary_task_id().as_deref(), Some("b-2"));
    hud.remove("b-2");
    assert_eq!(hud.primary_task_id().as_deref(), None);
}

#[test]
fn progress_hud_reconcile_drops_stale_tasks_missing_from_resync_snapshot() {
    let mut hud = ActiveTaskHud::default();
    hud.observe(hud_snapshot("stale-1", "downloading"));
    hud.observe(hud_snapshot("live-2", "recording"));
    assert_eq!(hud.primary_task_id().as_deref(), Some("stale-1"));

    let next = hud.reconcile(&[
        hud_snapshot("stale-1", "completed"),
        hud_snapshot("live-2", "recording"),
    ]);
    assert_eq!(next.as_ref().map(|t| t.task_id.as_str()), Some("live-2"));
    assert_eq!(hud.primary_task_id().as_deref(), Some("live-2"));

    assert!(hud.reconcile(&[]).is_none());
    assert_eq!(hud.primary_task_id(), None);
}

#[test]
fn displayed_handoff_location_hides_credentials_and_signed_query() {
    let shown = safe_display_url(
        "https://name:secret@cdn.example.test/media/1080/movie.mp4?token=private#track",
    );
    assert_eq!(shown, "cdn.example.test/1080/movie.mp4");
    assert!(!shown.contains("secret"));
    assert!(!shown.contains("token"));
}

#[test]
fn browser_handoff_summary_uses_real_kind_suffix_and_category() {
    let offer = ResourceOffer {
        resource_kind: ResourceKind::Hls,
        size: 128 * 1024 * 1024,
        mime_type: "application/vnd.apple.mpegurl".into(),
        ..Default::default()
    };
    assert_eq!(
        download_category("movie.m3u8", "", offer.resource_kind),
        "media"
    );
    assert_eq!(
        file_extension("movie.M3U8?token=secret").as_deref(),
        Some("m3u8")
    );
    assert_eq!(
        format_resource_meta(&offer, "movie.m3u8"),
        "HLS · .m3u8 · 128.0 MB"
    );
    assert_eq!(
        format_request_details(&offer),
        "请求方式：GET · 内容类型：application/vnd.apple.mpegurl"
    );
    assert_eq!(
        download_category("setup.exe", "", ResourceKind::File),
        "program"
    );
    assert_eq!(
        download_category("bundle.7z", "", ResourceKind::File),
        "archive"
    );
}

#[test]
fn segment_blocks_and_connection_summary_format_clean_chinese_telemetry() {
    let task = TaskSnapshot {
        active_workers: 2,
        completed_ranges: 1,
        total_ranges: 3,
        total_bytes: Some(1024 * 1024),
        connection_hint: "动态分段传输中".into(),
        connection_parts: vec![
            ConnectionPart {
                start: 0,
                end: 512 * 1024 - 1,
                done: 512 * 1024,
                state: "done".into(),
            },
            ConnectionPart {
                start: 512 * 1024,
                end: 768 * 1024 - 1,
                done: 128 * 1024,
                state: "active".into(),
            },
            ConnectionPart {
                start: 768 * 1024,
                end: 1024 * 1024 - 1,
                done: 0,
                state: "queued".into(),
            },
        ],
        ..Default::default()
    };
    let blocks = build_segment_blocks(&task);
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0].state.as_str(), "done");
    assert_eq!(blocks[1].state.as_str(), "active");
    assert_eq!(blocks[2].state.as_str(), "queued");
    assert_eq!(blocks[0].width_ratio, 0.5);
    assert_eq!(blocks[1].fill_ratio, 0.5);
    let mut starting = task.clone();
    starting.connection_parts[1].done = 1;
    let starting_blocks = build_segment_blocks(&starting);
    assert_eq!(starting_blocks[1].fill_ratio, 1.0 / (256 * 1024) as f32);

    let summary = format_connection_summary(&task);
    assert_eq!(summary, "2 个活动连接 · 已完成 1/3 分段");
    let rows = super::build_connection_rows(&task);
    assert_eq!(rows.len(), blocks.len());
    assert_eq!(rows[0].label, "已完成");
    assert_eq!(rows[1].label, "传输中");
    assert_eq!(rows[1].written, "128.0 KB");
    assert_eq!(rows[2].label, "待分配");
}

#[test]
fn confirm_duplicate_detection_is_variant_aware_for_adaptive_masters() {
    use super::VariantSelection;
    use std::collections::HashMap;

    let master = "https://cdn.example.test/video/master.m3u8";
    let existing = TaskSnapshot {
        task_id: "task-720".into(),
        url: master.into(),
        filename: "movie-720p.mp4".into(),
        resource_kind: ResourceKind::Hls,
        status: "downloading".into(),
        ..Default::default()
    };
    let mut variants = HashMap::new();
    variants.insert(
        "task-720".to_string(),
        VariantSelection {
            preferred_variant_id: "v720".into(),
            preferred_height: 720,
            preferred_bandwidth: 2_500_000,
        },
    );

    let same_variant = ResourceOffer {
        url: master.into(),
        resource_kind: ResourceKind::Hls,
        preferred_variant_id: "v720".into(),
        preferred_height: 720,
        preferred_bandwidth: 2_500_000,
        ..Default::default()
    };
    assert!(
        find_duplicate_task(std::slice::from_ref(&existing), &variants, &same_variant).is_some()
    );

    let different_height = ResourceOffer {
        preferred_variant_id: "v1080".into(),
        preferred_height: 1080,
        preferred_bandwidth: 5_000_000,
        ..same_variant.clone()
    };
    assert!(find_duplicate_task(
        std::slice::from_ref(&existing),
        &variants,
        &different_height
    )
    .is_none());

    let different_variant_id_only = ResourceOffer {
        preferred_variant_id: "v720-alt".into(),
        ..same_variant.clone()
    };
    assert!(find_duplicate_task(
        std::slice::from_ref(&existing),
        &variants,
        &different_variant_id_only
    )
    .is_none());

    // Even without recorded handoff variant history, an explicit adaptive variant
    // does not falsely warn against a master-URL task.
    assert!(find_duplicate_task(&[existing], &HashMap::new(), &different_height).is_none());
}

#[test]
fn confirm_meta_and_details_include_chosen_quality_and_sanitized_variant_hint() {
    let offer = ResourceOffer {
        resource_kind: ResourceKind::Dash,
        size: 64 * 1024 * 1024,
        mime_type: "application/dash+xml".into(),
        preferred_height: 1080,
        preferred_bandwidth: 4_800_000,
        preferred_variant_id: "https://user:secret@cdn.example.test/hls/1080p.m3u8?token=private"
            .into(),
        ..Default::default()
    };
    assert_eq!(
        format_resource_meta(&offer, "movie.mpd"),
        "DASH · .mpd · 64.0 MB · 1080p · 4.8 Mbps"
    );
    let details = format_request_details(&offer);
    assert!(details.contains("清晰度：1080p"));
    assert!(details.contains("码率：4.8 Mbps"));
    assert!(details.contains("轨道：1080p.m3u8"));
    assert!(!details.contains("secret"));
    assert!(!details.contains("token"));

    let id_only = ResourceOffer {
        resource_kind: ResourceKind::Dash,
        preferred_variant_id: "rep-avc-high".into(),
        ..Default::default()
    };
    assert_eq!(
        format_resource_meta(&id_only, "stream.mpd"),
        "DASH · .mpd · 大小未知 · 轨道 rep-avc-high"
    );
}

#[test]
fn clipboard_offer_filter_deduplicates_empty_repeats_and_expires_after_cooldown() {
    use super::ClipboardOfferFilter;
    use std::time::{Duration, Instant};

    let mut filter = ClipboardOfferFilter::default();
    let t0 = Instant::now();
    assert_eq!(filter.accept(&[], t0), None);
    assert_eq!(filter.accept(&["  ".into(), "\t".into()], t0), None);

    let batch = vec![
        " https://example.test/a.mp4 ".into(),
        "https://example.test/a.mp4".into(),
        "https://example.test/b.mp4".into(),
    ];
    assert_eq!(
        filter.accept(&batch, t0),
        Some(vec![
            "https://example.test/a.mp4".into(),
            "https://example.test/b.mp4".into(),
        ])
    );
    // Immediate repeat is suppressed to avoid dialog spam.
    assert_eq!(filter.accept(&batch, t0 + Duration::from_secs(5)), None);
    // Distinct batch is accepted immediately.
    assert_eq!(
        filter.accept(
            &["https://example.test/c.mp4".into()],
            t0 + Duration::from_secs(6)
        ),
        Some(vec!["https://example.test/c.mp4".into()])
    );
    // After cooldown elapses, re-copying the earlier batch is accepted again.
    assert_eq!(
        filter.accept(&batch, t0 + Duration::from_secs(31)),
        Some(vec![
            "https://example.test/a.mp4".into(),
            "https://example.test/b.mp4".into(),
        ])
    );
}

#[test]
fn presenter_settings_preserves_mru_dirs_and_maps_queue_profiles_across_reloads() {
    let initial: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 1,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0,
        "download_dir": "D:\\Downloads",
        "category_dir_media": "D:\\Media",
        "category_dir_archive": "D:\\Archives",
        "queue_profiles": [
            {"id": "default", "name": "默认队列", "priority": 0},
            {"id": "night", "name": "夜间队列", "priority": 10}
        ]
    }))
    .unwrap();
    let mut presenter = PresenterSettings::from_response(Some(&initial));
    let mut runtime = PresenterRuntimeSettings::from_response(Some(&initial));
    presenter.record_recent_dir(r"E:\Projects\");
    presenter.record_recent_dir(r"E:\Projects");
    let dirs = presenter.recent_dirs_for(r"D:\Media");
    assert_eq!(dirs[0], r"E:\Projects");
    assert_eq!(dirs[1], r"D:\Downloads");
    assert_eq!(dirs[2], r"D:\Media");
    assert_eq!(presenter.queue_id_at(0), "default");
    assert_eq!(presenter.queue_id_at(1), "night");

    // Settings reload keeps session MRU directories intact.
    let reloaded = settings_response(r"D:\Downloads2");
    assert!(update_presenter_settings(&reloaded, &mut presenter, &mut runtime).is_some());
    let dirs_after = presenter.recent_dirs_for(r"D:\Downloads2");
    assert_eq!(dirs_after[0], r"E:\Projects");
    assert_eq!(dirs_after[1], r"D:\Downloads2");
}

#[test]
fn confirm_window_selectors_populate_queues_and_recent_dirs_offscreen() {
    use super::{sync_confirm_selectors, ConfirmWindow};
    use slint::Model;

    crate::offscreen::OffscreenPlatform::init_test();
    let confirm = ConfirmWindow::new().unwrap();
    let response: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 1,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_kib": 0,
        "download_dir": "D:\\Downloads",
        "category_dir_media": "D:\\Media",
        "queue_profiles": [
            {"id": "fast", "name": "高速队列", "priority": -5},
            {"id": "default", "name": "默认队列", "priority": 0}
        ]
    }))
    .unwrap();
    let mut settings = PresenterSettings::from_response(Some(&response));
    settings.record_recent_dir(r"F:\Custom");
    sync_confirm_selectors(&confirm, &settings, r"D:\Media", Some("default"));
    assert_eq!(
        confirm
            .get_queue_names()
            .iter()
            .map(String::from)
            .collect::<Vec<_>>(),
        vec!["高速队列", "默认队列"]
    );
    assert_eq!(confirm.get_queue_index(), 1);
    assert_eq!(
        confirm
            .get_recent_dirs()
            .iter()
            .map(|folder| String::from(folder.path))
            .collect::<Vec<_>>(),
        vec![r"F:\Custom", r"D:\Downloads", r"D:\Media"]
    );
    assert_eq!(confirm.get_recent_dir_index(), 2);

    settings.record_recent_dir(r"E:/课程/甲/素材");
    settings.record_recent_dir(r"E:\课程\乙\素材");
    sync_confirm_selectors(&confirm, &settings, r"E:\课程\甲\素材", None);
    let recent = confirm.get_recent_dirs();
    assert_eq!(confirm.get_recent_dir_index(), 1);
    assert_eq!(recent.row_data(0).unwrap().label.as_str(), r"乙\素材");
    assert_eq!(recent.row_data(1).unwrap().label.as_str(), "甲/素材");
    assert_eq!(recent.row_data(1).unwrap().path.as_str(), "E:/课程/甲/素材");
    super::sync_recent_dir_index(&confirm, "e:/课程/乙/素材/");
    assert_eq!(confirm.get_recent_dir_index(), 0);
    super::sync_recent_dir_index(&confirm, "E:/课程/丙");
    assert_eq!(confirm.get_recent_dir_index(), -1);
}

#[test]
fn presenter_settings_parses_quick_download_and_speed_limit_flags() {
    let response: CorePipeResponse = serde_json::from_value(serde_json::json!({
        "type": "settings",
        "request_id": 1,
        "takeover_enabled": true,
        "takeover_minimum_bytes": 0,
        "speed_limit_kib": 512,
        "speed_limit_enabled": true,
        "quick_download_enabled": true,
        "download_dir": "D:\\Downloads"
    }))
    .unwrap();
    let parsed = PresenterSettings::from_response(Some(&response));
    assert_eq!(parsed.speed_limit_kib, 512);
    assert!(parsed.speed_limit_enabled);
    assert!(parsed.quick_download_enabled);

    let disabled = settings_response("D:\\Downloads");
    let parsed_disabled = PresenterSettings::from_response(Some(&disabled));
    assert!(!parsed_disabled.speed_limit_enabled);
    assert!(!parsed_disabled.quick_download_enabled);
}

#[test]
fn quick_download_detects_active_hls_targets_after_remux_setting_changes() {
    use super::evaluate_quick_download;
    use std::collections::HashMap;

    let settings = PresenterSettings {
        download_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        quick_download_enabled: true,
        hls_remux_ts_to_mp4: true,
        ..Default::default()
    };
    for (kind, status) in [
        (ResourceKind::Hls, "downloading"),
        (ResourceKind::Live, "recording"),
        (ResourceKind::Hls, "merging"),
        (ResourceKind::Live, "checking"),
    ] {
        let existing = TaskSnapshot {
            task_id: "active-hls".into(),
            resource_kind: kind,
            status: status.into(),
            url: "https://cdn.example.test/hls/clip.m3u8".into(),
            filename: "clip.m3u8".into(),
            download_dir: settings.download_dir.clone(),
            ..Default::default()
        };
        for filename in ["clip.ts", "clip.mp4", "other.ts"] {
            let offer = ResourceOffer {
                handoff_id: format!("handoff-{filename}"),
                url: format!("https://cdn.example.test/files/{filename}"),
                filename: filename.into(),
                resource_kind: ResourceKind::File,
                ..Default::default()
            };
            let tasks = std::slice::from_ref(&existing);
            let variants = HashMap::new();
            assert_eq!(
                evaluate_quick_download(&offer, &settings, tasks, &variants).is_none(),
                filename != "other.ts",
                "{kind:?} {status}: {filename}"
            );
            assert_eq!(
                super::find_duplicate_match_with_remux(
                    tasks,
                    &variants,
                    &offer,
                    &settings.download_dir,
                    filename,
                    settings.hls_remux_ts_to_mp4,
                )
                .map(|found| found.kind),
                (filename != "other.ts").then_some(super::DuplicateMatchKind::SameTargetPath),
            );
        }
    }
}

#[test]
fn quick_download_auto_accept_gates_on_settings_legal_duplicates_and_valid_target() {
    use super::{evaluate_quick_download, QuickDownloadPlan};
    use std::collections::HashMap;

    let dir = std::env::temp_dir().to_string_lossy().into_owned();
    let mut settings = PresenterSettings {
        download_dir: dir.clone(),
        quick_download_enabled: true,
        ..Default::default()
    };
    let offer = ResourceOffer {
        handoff_id: "h-quick-1".into(),
        url: "https://cdn.example.test/archive.zip".into(),
        filename: "archive.zip".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };

    assert_eq!(
        evaluate_quick_download(&offer, &settings, &[], &HashMap::new()),
        Some(QuickDownloadPlan {
            handoff_id: "h-quick-1".into(),
            filename: "archive.zip".into(),
            download_dir: dir.clone(),
            queue_id: "default".into(),
        })
    );

    // Duplicate task falls back to ConfirmWindow.
    let existing = TaskSnapshot {
        task_id: "t-1".into(),
        url: offer.url.clone(),
        filename: "archive.zip".into(),
        status: "downloading".into(),
        ..Default::default()
    };
    assert_eq!(
        evaluate_quick_download(
            &offer,
            &settings,
            std::slice::from_ref(&existing),
            &HashMap::new(),
        ),
        None
    );
    let dash = ResourceOffer {
        filename: "archive.mp4".into(),
        resource_kind: ResourceKind::Dash,
        ..offer.clone()
    };
    let existing_file = TaskSnapshot {
        download_dir: dir.clone(),
        ..existing
    };
    assert!(evaluate_quick_download(
        &dash,
        &settings,
        std::slice::from_ref(&existing_file),
        &HashMap::new(),
    )
    .is_some());
    for (filename, existing_name, existing_url, existing_kind) in [
        (
            "archive.mp4",
            "archive.mp4",
            offer.url.as_str(),
            ResourceKind::File,
        ),
        (
            "archive.mpd",
            "archive.mp4",
            offer.url.as_str(),
            ResourceKind::File,
        ),
        ("A&B.mpd", "A_B.mp4", offer.url.as_str(), ResourceKind::File),
        (
            "clip.mpd",
            "",
            "https://cdn.example.test/clip.m3u8",
            ResourceKind::Hls,
        ),
    ] {
        let existing = TaskSnapshot {
            filename: existing_name.into(),
            url: existing_url.into(),
            resource_kind: existing_kind,
            output_path: dir.clone(),
            ..existing_file.clone()
        };
        let dash_same_target = ResourceOffer {
            filename: filename.into(),
            ..dash.clone()
        };
        let tasks = std::slice::from_ref(&existing);
        assert_eq!(
            evaluate_quick_download(&dash_same_target, &settings, tasks, &HashMap::new()),
            None
        );
        assert_eq!(
            find_duplicate_match(tasks, &HashMap::new(), &dash_same_target, &dir, filename)
                .unwrap()
                .kind,
            super::DuplicateMatchKind::SameTargetPath
        );
    }

    // With TS->MP4 remux disabled, HLS clip.m3u8 can publish clip.ts and must warn/fallback.
    let existing_ts = TaskSnapshot {
        filename: "clip.ts".into(),
        url: "https://cdn.example.test/files/clip.ts".into(),
        resource_kind: ResourceKind::File,
        output_path: dir.clone(),
        ..existing_file.clone()
    };
    let hls_offer = ResourceOffer {
        handoff_id: "h-hls-ts".into(),
        url: "https://cdn.example.test/hls/clip.m3u8".into(),
        filename: "clip.m3u8".into(),
        resource_kind: ResourceKind::Hls,
        ..Default::default()
    };
    assert!(evaluate_quick_download(
        &hls_offer,
        &settings,
        std::slice::from_ref(&existing_ts),
        &HashMap::new(),
    )
    .is_some());
    settings.hls_remux_ts_to_mp4 = false;
    assert_eq!(
        evaluate_quick_download(
            &hls_offer,
            &settings,
            std::slice::from_ref(&existing_ts),
            &HashMap::new(),
        ),
        None
    );
    assert_eq!(
        super::find_duplicate_match_with_remux(
            std::slice::from_ref(&existing_ts),
            &HashMap::new(),
            &hls_offer,
            &dir,
            "clip.m3u8",
            false,
        )
        .unwrap()
        .kind,
        super::DuplicateMatchKind::SameTargetPath
    );
    settings.hls_remux_ts_to_mp4 = true;

    // Invalid filename falls back to ConfirmWindow.
    let bad_name = ResourceOffer {
        filename: "CON.zip".into(),
        ..offer.clone()
    };
    assert_eq!(
        evaluate_quick_download(&bad_name, &settings, &[], &HashMap::new()),
        None
    );

    // Quick download disabled falls back to ConfirmWindow.
    settings.quick_download_enabled = false;
    assert_eq!(
        evaluate_quick_download(&offer, &settings, &[], &HashMap::new()),
        None
    );
}

#[test]
fn progress_hud_pause_in_place_pins_task_and_resumes_smoothly() {
    let mut hud = ActiveTaskHud::default();
    assert_eq!(
        hud.observe(hud_snapshot("t-1", "downloading"))
            .as_ref()
            .map(|t| t.status.as_str()),
        Some("downloading")
    );
    hud.mark_pause_requested("t-1");
    // Transfer events and a reconnect can race the command before the engine confirms it.
    hud.observe(hud_snapshot("t-1", "downloading"));
    hud.reconcile(&[hud_snapshot("t-1", "downloading")]);
    let paused = hud
        .observe(hud_snapshot("t-1", "paused"))
        .expect("HUD-initiated pause should stay pinned");
    assert_eq!(paused.task_id, "t-1");
    assert_eq!(paused.status, "paused");
    assert_eq!(hud.primary_task_id().as_deref(), Some("t-1"));
    assert_eq!(hud.task_position(), (1, 1));

    // Reconcile preserves a HUD-pinned paused task while still paused.
    let reconciled = hud
        .reconcile(&[hud_snapshot("t-1", "paused")])
        .expect("reconcile should keep HUD-pinned paused task");
    assert_eq!(reconciled.status, "paused");

    // Resuming in place returns to active state and clears the pause pin.
    let resumed = hud
        .observe(hud_snapshot("t-1", "downloading"))
        .expect("resumed task stays visible");
    assert_eq!(resumed.status, "downloading");
    // After resume, a later external pause (without mark_pause_requested) drops cleanly.
    assert!(hud.observe(hud_snapshot("t-1", "paused")).is_none());
    assert_eq!(hud.primary_task_id(), None);
}

#[test]
fn progress_hud_external_pause_never_pops_or_pins_untracked_task() {
    let mut hud = ActiveTaskHud::default();
    // Pausing externally when HUD wasn't showing the task must never pop a HUD.
    assert!(hud.observe(hud_snapshot("ext-1", "paused")).is_none());
    assert_eq!(hud.task_position(), (0, 0));

    // Calling mark_pause_requested on an untracked task does not pin it either.
    hud.mark_pause_requested("ext-2");
    assert!(hud.observe(hud_snapshot("ext-2", "paused")).is_none());
    assert_eq!(hud.primary_task_id(), None);
}

#[test]
fn progress_hud_dismiss_cancel_complete_and_delete_clear_pinned_paused_task() {
    // 1. Closing/dismissing HUD drops pinned paused tasks.
    let mut hud = ActiveTaskHud::default();
    hud.observe(hud_snapshot("t-1", "downloading"));
    hud.mark_pause_requested("t-1");
    hud.observe(hud_snapshot("t-1", "paused"));
    assert!(hud.dismiss_paused().is_none());
    assert_eq!(hud.primary_task_id(), None);

    // 2. Canceling clears pinned paused task.
    hud.observe(hud_snapshot("t-2", "downloading"));
    hud.mark_pause_requested("t-2");
    hud.observe(hud_snapshot("t-2", "paused"));
    assert!(hud.observe(hud_snapshot("t-2", "canceled")).is_none());

    // 3. Completing clears pinned paused task.
    hud.observe(hud_snapshot("t-3", "downloading"));
    hud.mark_pause_requested("t-3");
    hud.observe(hud_snapshot("t-3", "paused"));
    assert!(hud.observe(hud_snapshot("t-3", "completed")).is_none());

    // 4. Deleting clears pinned paused task.
    hud.observe(hud_snapshot("t-4", "downloading"));
    hud.mark_pause_requested("t-4");
    hud.observe(hud_snapshot("t-4", "paused"));
    assert!(hud.remove("t-4").is_none());

    // 5. Failed pause IPC clears pin cleanly.
    hud.observe(hud_snapshot("t-5", "downloading"));
    hud.mark_pause_requested("t-5");
    hud.clear_pause_pin("t-5");
    assert!(hud.observe(hud_snapshot("t-5", "paused")).is_none());

    // A paused snapshot received before the error reply is also unpinned.
    hud.observe(hud_snapshot("t-6", "downloading"));
    hud.mark_pause_requested("t-6");
    hud.observe(hud_snapshot("t-6", "paused"));
    hud.clear_pause_pin("t-6");
    assert!(hud.current_snapshot().is_none());

    // A late pause error must not dismiss a download failure received meanwhile.
    hud.observe(hud_snapshot("t-7", "downloading"));
    hud.mark_pause_requested("t-7");
    let mut failed = hud_snapshot("t-7", "failed");
    failed.error_message = Some("连接中断".into());
    hud.observe(failed);
    hud.clear_pause_pin("t-7");
    let shown = hud.current_snapshot().expect("failure must remain visible");
    assert_eq!(shown.task_id, "t-7");
    assert_eq!(shown.status, "failed");
    assert_eq!(shown.error_message.as_deref(), Some("连接中断"));
}

#[test]
fn progress_hud_multi_task_switcher_cycles_and_tracks_position() {
    let mut hud = ActiveTaskHud::default();
    assert_eq!(hud.task_position(), (0, 0));
    assert!(hud.cycle(1).is_none());

    hud.observe(hud_snapshot("task-a", "downloading"));
    hud.observe(hud_snapshot("task-b", "downloading"));
    hud.observe(hud_snapshot("task-c", "recording"));
    assert_eq!(hud.primary_task_id().as_deref(), Some("task-a"));
    assert_eq!(hud.task_position(), (1, 3));

    // Cycle forward through all three tasks and wrap around.
    assert_eq!(
        hud.cycle(1).as_ref().map(|t| t.task_id.as_str()),
        Some("task-b")
    );
    assert_eq!(hud.task_position(), (2, 3));
    assert_eq!(
        hud.cycle(1).as_ref().map(|t| t.task_id.as_str()),
        Some("task-c")
    );
    assert_eq!(hud.task_position(), (3, 3));
    assert_eq!(
        hud.cycle(1).as_ref().map(|t| t.task_id.as_str()),
        Some("task-a")
    );
    assert_eq!(hud.task_position(), (1, 3));

    // Cycle backward wraps to the last task.
    assert_eq!(
        hud.cycle(-1).as_ref().map(|t| t.task_id.as_str()),
        Some("task-c")
    );
    assert_eq!(hud.task_position(), (3, 3));

    // Progress updates on other tasks do not steal the user's selected task.
    let shown = hud.observe(hud_snapshot("task-a", "downloading")).unwrap();
    assert_eq!(shown.task_id, "task-c");
    assert_eq!(hud.task_position(), (3, 3));

    // When the selected task finishes, selection falls back cleanly to the earliest task.
    let fallback = hud.observe(hud_snapshot("task-c", "completed")).unwrap();
    assert_eq!(fallback.task_id, "task-a");
    assert_eq!(hud.task_position(), (1, 2));
}

#[test]
fn progress_hud_status_line_speed_curve_and_segment_summary() {
    use super::{
        build_progress_speed_data, format_hud_connection_summary, format_progress_headline,
        format_progress_status_line,
    };

    let mb = 1024 * 1024;
    let parts: Vec<ConnectionPart> = (0..12)
        .map(|i| ConnectionPart {
            start: i * mb,
            end: (i + 1) * mb - 1,
            done: if i % 4 == 0 {
                mb
            } else if i % 4 == 1 {
                mb / 2
            } else if i % 4 == 2 {
                mb / 4
            } else {
                0
            },
            state: match i % 4 {
                0 => "done",
                1 => "active",
                2 => "retrying",
                _ => "queued",
            }
            .into(),
        })
        .collect();
    let task = TaskSnapshot {
        status: "downloading".into(),
        speed_bytes_per_sec: 4 * mb,
        active_workers: 3,
        speed_history: (1..=50).map(|n| n * 100 * 1024).collect(),
        connection_parts: parts,
        ..Default::default()
    };

    let (curve, stats) = build_progress_speed_data(&task);
    assert_eq!(curve.len(), 40);
    assert!((curve[39] - 1.0).abs() < 0.001);
    assert!(stats.contains("峰值"));
    assert!(stats.contains("平均"));

    let summary = format_hud_connection_summary(&task);
    assert_eq!(summary, "3 个连接 · 已完成 3/12 段");

    let mut sized = TaskSnapshot {
        status: "downloading".into(),
        downloaded_bytes: 32 * mb,
        total_bytes: Some(128 * mb),
        speed_bytes_per_sec: mb,
        eta_seconds: Some(96),
        ..Default::default()
    };
    assert_eq!(
        format_progress_status_line(&sized, None),
        "32.0 MB / 128.0 MB · 1.0 MB/s · 剩余 1 分 36 秒"
    );
    assert_eq!(format_progress_headline(&sized, true), "正在下载 · 25%");
    sized.status = "paused".into();
    assert_eq!(
        format_progress_status_line(&sized, None),
        "32.0 MB / 128.0 MB"
    );
    assert_eq!(format_progress_headline(&sized, true), "已暂停 · 25%");
    assert_eq!(format_progress_headline(&sized, false), "已暂停");
}

#[test]
fn split_name_tail_keeps_episode_suffix_visible() {
    use super::split_name_tail;

    assert_eq!(
        split_name_tail("short.mp4"),
        ("short.mp4".to_string(), String::new())
    );
    let long = "【4K 超清】2026 年度纪录片《山川湖海》完整版 中文字幕 第 01 集.mp4";
    let (head, tail) = split_name_tail(long);
    assert_eq!(format!("{head}{tail}"), long);
    assert!(head.starts_with("【4K 超清】"));
    assert_eq!(tail, "第 01 集.mp4");
}

#[test]
fn progress_window_logical_size_grows_only_in_height_when_expanded() {
    use super::progress_window_logical_size;

    let (w_compact, h_compact) = progress_window_logical_size(false, false);
    let (w_expanded, h_expanded) = progress_window_logical_size(true, false);
    assert_eq!(
        progress_window_logical_size(true, true),
        (w_expanded, h_expanded)
    );
    assert!(progress_window_logical_size(false, true).1 > h_compact);
    assert_eq!(w_compact, w_expanded);
    assert!(h_expanded > h_compact + 100.0);
}

#[test]
fn progress_window_fixture_populates_compact_and_expanded_offscreen() {
    use super::{populate_progress_fixture, ProgressWindow};
    use slint::Model;

    crate::offscreen::OffscreenPlatform::init_test();
    let compact = ProgressWindow::new().unwrap();
    populate_progress_fixture(&compact, false);
    assert!(!compact.get_expanded());
    assert_eq!(compact.get_task_index(), 1);
    assert_eq!(compact.get_task_count(), 3);
    assert!(compact.get_status_line().contains("MB/s"));
    assert!(compact.get_speed_history().row_count() >= 10);
    assert!(!compact.get_speed_stats().is_empty());

    let expanded = ProgressWindow::new().unwrap();
    populate_progress_fixture(&expanded, true);
    assert!(expanded.get_expanded());
    assert!(expanded.get_connection_summary().contains("个连接"));
    assert_eq!(expanded.get_headline().as_str(), "正在下载 · 64%");
}

#[test]
fn duplicate_detection_ignores_shared_placeholder_url_of_browser_local_files() {
    use super::DuplicateMatchKind;
    use std::collections::HashMap;

    let placeholder = "data:application/octet-stream,";
    let imported = TaskSnapshot {
        task_id: "task-local-1".into(),
        url: placeholder.into(),
        source_page_url: "http://127.0.0.1:18765/page".into(),
        download_dir: r"C:\Users\Admin\Downloads".into(),
        filename: "normal-link (2).bin".into(),
        output_path: r"C:\Users\Admin\Downloads\normal-link (2).bin".into(),
        resource_kind: ResourceKind::File,
        status: "completed".into(),
        ..Default::default()
    };
    let local_offer = |filename: &str| ResourceOffer {
        url: placeholder.into(),
        local_source_path: Some(format!(r"C:\Users\Admin\Downloads\{filename}")),
        source_page_url: "http://127.0.0.1:18765/page".into(),
        filename: filename.into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let tasks = std::slice::from_ref(&imported);
    let dir = r"C:\Users\Admin\Downloads";

    // 另一个文件：占位地址相同，但不是重复任务。
    assert!(find_duplicate_match(
        tasks,
        &HashMap::new(),
        &local_offer("post-download.bin"),
        dir,
        "post-download.bin",
    )
    .is_none());

    // 目标路径真的撞上已有任务时仍然提示。
    let found = find_duplicate_match(
        tasks,
        &HashMap::new(),
        &local_offer("normal-link (2).bin"),
        dir,
        "normal-link (2).bin",
    )
    .expect("same page and filename must still be reported");
    assert_eq!(found.task.task_id, "task-local-1");

    // 没有本地源文件的普通交接仍按地址判重。
    let remote = ResourceOffer {
        url: placeholder.into(),
        filename: "other.bin".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let found = find_duplicate_match(tasks, &HashMap::new(), &remote, dir, "other.bin")
        .expect("offers without a local source keep URL matching");
    assert_eq!(found.kind, DuplicateMatchKind::SameUrl);
}

#[test]
fn duplicate_detection_catches_rotating_github_release_urls_and_target_path_matches() {
    use super::{format_duplicate_notice, url_without_signing_params, DuplicateMatchKind};
    use std::collections::HashMap;

    let paused_github_task = TaskSnapshot {
        task_id: "task-ytdlp-paused".into(),
        url: "https://objects.githubusercontent.com/github-production-release-asset-2e65be/307260205/asset-1?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Date=20261125T050000Z&X-Amz-Expires=300&X-Amz-Signature=aaaa1111&repo_id=307260205".into(),
        source_page_url: "https://github.com/yt-dlp/yt-dlp/releases".into(),
        download_dir: r"C:\Users\Admin\Downloads".into(),
        filename: "yt-dlp.exe".into(),
        resource_kind: ResourceKind::File,
        status: "paused".into(),
        ..Default::default()
    };

    // 1. Rotating GitHub Release signed URL (different X-Amz-Date & X-Amz-Signature).
    let second_click = ResourceOffer {
        url: "https://objects.githubusercontent.com/github-production-release-asset-2e65be/307260205/asset-1?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Date=20261125T050215Z&X-Amz-Expires=300&X-Amz-Signature=bbbb2222&repo_id=307260205".into(),
        source_page_url: "https://github.com/yt-dlp/yt-dlp/releases/".into(),
        filename: "yt-dlp.exe".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    assert_eq!(
        url_without_signing_params(&paused_github_task.url),
        url_without_signing_params(&second_click.url)
    );
    assert_eq!(url_without_signing_params(""), "");
    assert_eq!(url_without_signing_params("   #fragment  "), "");
    assert_eq!(
        url_without_signing_params(" ftp://files.example.org/pub/archive.tar.gz#readme "),
        "ftp://files.example.org/pub/archive.tar.gz"
    );
    assert_eq!(
        url_without_signing_params("  magnet:?xt=urn:btih:abcdef123456#tracker  "),
        "magnet:?xt=urn:btih:abcdef123456"
    );
    let bili_task_url = "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/12/34/567890-1-30080.m4s?e=ig8euxZM&uipk=5&nbs=1&deadline=1730000000&gen=playurlv2&os=cosbv&oi=11111&trid=aaaa1111&mid=12345&platform=pc&og=cos&upsig=deadbeef1111&uparams=e,uipk,nbs,deadline,gen,os,oi,trid,mid,platform,og&orderid=0,3&logo=80000000";
    let bili_offer_url = "https://UPOS-SZ-MIRRORCOS.bilivideo.com:443/upgcxcode/12/34/567890-1-30080.m4s?e=different&uipk=5&nbs=1&deadline=1730099999&gen=playurlv2&os=bcache&oi=22222&trid=bbbb2222&mid=99999&platform=html5&og=hw&upsig=cafebabe2222&uparams=e,deadline,trid&orderid=1,3&logo=00000000#frag";
    assert_eq!(
        url_without_signing_params(bili_task_url),
        url_without_signing_params(bili_offer_url)
    );
    let found = find_duplicate_match(
        std::slice::from_ref(&paused_github_task),
        &HashMap::new(),
        &second_click,
        r"C:\Users\Admin\Downloads",
        "yt-dlp.exe",
    )
    .expect("rotating GitHub Release signed URL must be detected as duplicate");
    assert_eq!(found.task.task_id, "task-ytdlp-paused");
    assert_eq!(found.kind, DuplicateMatchKind::SameUrl);
    let (notice_text, dup_id) = format_duplicate_notice(found);
    assert_eq!(notice_text, "已有同一地址的任务：yt-dlp.exe（已暂停）");
    assert_eq!(dup_id, "task-ytdlp-paused");

    // 2. Rotating CDN host/path on the same GitHub Release source page.
    let different_cdn_host = ResourceOffer {
        url: "https://release-assets.githubusercontent.com/other-blob/yt-dlp.exe?se=2026-11-25&sig=zzzz".into(),
        source_page_url: "https://github.com/yt-dlp/yt-dlp/releases".into(),
        filename: "YT-DLP.EXE".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let found_page = find_duplicate_match(
        std::slice::from_ref(&paused_github_task),
        &HashMap::new(),
        &different_cdn_host,
        r"D:\OtherDir",
        "YT-DLP.EXE",
    )
    .expect("same source_page_url + filename should detect duplicate");
    assert_eq!(found_page.task.task_id, "task-ytdlp-paused");
    assert_eq!(found_page.kind, DuplicateMatchKind::SameUrl);

    // 3. Different URL and no source_page_url, but exact same target folder + filename.
    let same_target_offer = ResourceOffer {
        url: "https://mirror.example.test/releases/yt-dlp.exe".into(),
        source_page_url: String::new(),
        filename: "yt-dlp.exe".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let found_path = find_duplicate_match(
        std::slice::from_ref(&paused_github_task),
        &HashMap::new(),
        &same_target_offer,
        "c:/users/admin/downloads/",
        "YT-DLP.EXE",
    )
    .expect("same download_dir + filename must detect duplicate");
    assert_eq!(found_path.task.task_id, "task-ytdlp-paused");
    assert_eq!(found_path.kind, DuplicateMatchKind::SameTargetPath);
    let (path_notice, _) = format_duplicate_notice(found_path);
    assert_eq!(path_notice, "已有同一文件的任务：yt-dlp.exe（已暂停）");

    let different_kind = TaskSnapshot {
        resource_kind: ResourceKind::Ftp,
        ..paused_github_task.clone()
    };
    let different_kind_tasks = std::slice::from_ref(&different_kind);
    let same_url = ResourceOffer {
        url: different_kind.url.clone(),
        ..second_click.clone()
    };
    assert!(find_duplicate_match(
        different_kind_tasks,
        &HashMap::new(),
        &same_url,
        r"D:\OtherDir",
        "yt-dlp.exe",
    )
    .is_none());
    let found = find_duplicate_match(
        different_kind_tasks,
        &HashMap::new(),
        &second_click,
        "c:/users/admin/downloads/",
        "yt-dlp.exe",
    )
    .expect("different resource kinds can still resolve to the same file");
    assert_eq!(found.kind, DuplicateMatchKind::SameTargetPath);

    // 4. Renaming copy to "yt-dlp (2).exe" clears duplicate match cleanly.
    assert!(find_duplicate_match(
        std::slice::from_ref(&paused_github_task),
        &HashMap::new(),
        &second_click,
        r"C:\Users\Admin\Downloads",
        "yt-dlp (2).exe",
    )
    .is_none());

    // 5. Cancelled tasks do not trigger heuristic path/source/signed-URL matches.
    let mut cancelled = paused_github_task.clone();
    cancelled.status = "canceled".into();
    assert!(find_duplicate_match(
        &[cancelled],
        &HashMap::new(),
        &second_click,
        r"C:\Users\Admin\Downloads",
        "yt-dlp.exe",
    )
    .is_none());

    // 6. Adaptive HLS/DASH streams with different variants are never falsely matched.
    let hls_task = TaskSnapshot {
        task_id: "hls-720".into(),
        url: "https://cdn.example.test/live/master.m3u8?token=aaa".into(),
        source_page_url: "https://video.example.test/watch/1".into(),
        download_dir: r"C:\Users\Admin\Videos".into(),
        filename: "show.mp4".into(),
        resource_kind: ResourceKind::Hls,
        status: "downloading".into(),
        ..Default::default()
    };
    let hls_1080 = ResourceOffer {
        url: "https://cdn.example.test/live/master.m3u8?token=bbb".into(),
        source_page_url: "https://video.example.test/watch/1".into(),
        filename: "show.mp4".into(),
        resource_kind: ResourceKind::Hls,
        preferred_height: 1080,
        preferred_variant_id: "v1080".into(),
        ..Default::default()
    };
    assert!(find_duplicate_match(
        &[hls_task],
        &HashMap::new(),
        &hls_1080,
        r"C:\Users\Admin\Videos",
        "show.mp4",
    )
    .is_none());
}

#[test]
fn progress_hud_processing_state_tracks_elapsed_and_avoids_misleading_100_percent() {
    use super::{
        format_progress_headline, format_progress_status_line, render_progress_hud,
        resize_progress_window, PresenterRuntimeSettings, ProgressWindow,
        PROGRESS_HUD_COMPACT_HEIGHT, PROGRESS_HUD_EXPANDED_HEIGHT,
    };
    use slint::ComponentHandle;
    use std::time::{Duration, Instant};

    crate::offscreen::OffscreenPlatform::init_test();

    let mut hud = ActiveTaskHud::default();
    let t0 = Instant::now();
    hud.observe_at(hud_snapshot("hls-1", "downloading"), t0);
    assert_eq!(hud.processing_elapsed_secs("hls-1", t0), None);

    let mut merging = TaskSnapshot {
        task_id: "hls-1".into(),
        filename: "episode.mp4".into(),
        resource_kind: ResourceKind::Hls,
        status: "merging".into(),
        downloaded_bytes: 50 * 1024 * 1024,
        total_bytes: Some(50 * 1024 * 1024),
        completed_ranges: 100,
        total_ranges: 100,
        ..Default::default()
    };
    let t1 = t0 + Duration::from_secs(5);
    hud.observe_at(merging.clone(), t1);
    assert_eq!(hud.processing_elapsed_secs("hls-1", t1), Some(0));

    // Subsequent merging snapshots preserve the original merge start timestamp.
    let t2 = t1 + Duration::from_secs(12);
    hud.observe_at(merging.clone(), t2);
    assert_eq!(hud.processing_elapsed_secs("hls-1", t2), Some(12));
    assert_eq!(format_progress_headline(&merging, false), "合并中");
    assert_eq!(
        format_progress_status_line(&merging, Some(12)),
        "50.0 MB · 已用时 0:12"
    );
    let checking = TaskSnapshot {
        status: "checking".into(),
        ..merging.clone()
    };
    assert_eq!(format_progress_headline(&checking, false), "校验中");
    assert_eq!(
        format_progress_status_line(&checking, Some(65)),
        "50.0 MB · 已用时 1:05"
    );

    let progress = ProgressWindow::new().unwrap();
    let settings = PresenterRuntimeSettings {
        show_progress: true,
        ..Default::default()
    };
    render_progress_hud(
        &progress.as_weak(),
        settings,
        &merging,
        (1, 1),
        "",
        Some(12),
        None,
    );
    assert!(progress.get_processing());
    assert!(!progress.get_progress_known());
    assert_eq!(progress.get_headline().as_str(), "合并中");
    assert_eq!(progress.get_status_line().as_str(), "50.0 MB · 已用时 0:12");

    // Compact <-> Expanded resize cleanly grows and shrinks back to compact height.
    resize_progress_window(&progress, true);
    assert!(progress.get_expanded());
    let expanded_size = progress
        .window()
        .size()
        .to_logical(progress.window().scale_factor());
    assert!((expanded_size.height - PROGRESS_HUD_EXPANDED_HEIGHT).abs() < 1.5);

    resize_progress_window(&progress, false);
    assert!(!progress.get_expanded());
    let compact_size = progress
        .window()
        .size()
        .to_logical(progress.window().scale_factor());
    assert!((compact_size.height - PROGRESS_HUD_COMPACT_HEIGHT).abs() < 1.5);

    // Finishing the task clears the processing clock.
    merging.status = "completed".into();
    hud.observe_at(merging, t2 + Duration::from_secs(3));
    assert_eq!(
        hud.processing_elapsed_secs("hls-1", t2 + Duration::from_secs(3)),
        None
    );
}

#[test]
fn confirm_window_defaults_remember_off_reresolves_category_until_overridden_and_checks_space() {
    use super::{sync_confirm_filename_category, ConfirmWindow, PresenterSettings};

    crate::offscreen::OffscreenPlatform::init_test();
    let confirm = ConfirmWindow::new().unwrap();
    assert!(
        !confirm.get_remember_directory(),
        "ConfirmWindow must not default remember_directory to true"
    );

    let settings = PresenterSettings {
        download_dir: r"D:\Downloads".into(),
        category_media: r"D:\Downloads\Media".into(),
        category_archive: r"D:\Downloads\Archives".into(),
        category_program: r"D:\Downloads\Programs".into(),
        category_other: r"D:\Downloads\Other".into(),
        ..Default::default()
    };

    // Initial media filename resolves media category & folder.
    confirm.set_filename("lecture.mp4".into());
    sync_confirm_filename_category(&confirm, &settings, ResourceKind::File, false);
    assert_eq!(confirm.get_category().as_str(), "media");
    assert_eq!(confirm.get_download_dir().as_str(), r"D:\Downloads\Media");

    // Changing extension to .zip dynamically switches category & save directory.
    confirm.set_filename("lecture-materials.zip".into());
    sync_confirm_filename_category(&confirm, &settings, ResourceKind::File, false);
    assert_eq!(confirm.get_category().as_str(), "archive");
    assert_eq!(
        confirm.get_download_dir().as_str(),
        r"D:\Downloads\Archives"
    );

    // Once the user manually overrides the directory, editing filename updates category
    // without clobbering their chosen folder.
    confirm.set_download_dir(r"F:\CustomProject".into());
    confirm.set_filename("installer.exe".into());
    sync_confirm_filename_category(&confirm, &settings, ResourceKind::File, true);
    assert_eq!(confirm.get_category().as_str(), "program");
    assert_eq!(confirm.get_download_dir().as_str(), r"F:\CustomProject");

    #[cfg(windows)]
    {
        let temp = std::env::temp_dir().to_string_lossy().into_owned();
        confirm.set_download_dir(temp.into());
        refresh_confirm_disk_space(&confirm, 1024);
        assert!(!confirm.get_free_space_low());
        assert!(confirm.get_free_space_hint().starts_with("磁盘可用 "));

        refresh_confirm_disk_space(&confirm, u64::MAX);
        assert!(confirm.get_free_space_low());
        assert!(confirm
            .get_free_space_hint()
            .starts_with("磁盘剩余空间不足"));
    }
}

#[test]
fn complete_toast_preserves_active_power_countdown_and_confirm_preview_strips_duplicate_slash() {
    use super::{apply_completed_snapshot_to_toast, format_save_preview, CompleteWindow};
    use slint::ComponentHandle;

    assert_eq!(format_save_preview(r"D:\", "movie.mp4"), r"D:\movie.mp4");
    assert_eq!(
        format_save_preview(r"D:\下载\媒体", "movie.mp4"),
        r"D:\下载\媒体\movie.mp4"
    );
    assert_eq!(
        format_save_preview(r"D:\下载\媒体\", "movie.mp4"),
        r"D:\下载\媒体\movie.mp4"
    );
    assert_eq!(format_save_preview("", "movie.mp4"), "movie.mp4");

    crate::offscreen::OffscreenPlatform::init_test();
    let complete = CompleteWindow::new().unwrap();
    complete.set_power_hint("关机 将在 180 秒后执行".into());
    complete.set_power_action_label("关机".into());
    complete.set_power_seconds(180);

    let finished = TaskSnapshot {
        task_id: "late-finish".into(),
        filename: "bonus.mp4".into(),
        status: "completed".into(),
        downloaded_bytes: 64 * 1024 * 1024,
        ..Default::default()
    };
    let progress = super::ProgressWindow::new().unwrap();
    let hud = super::ProgressHud::new(progress.as_weak(), None);
    complete.set_filename("earlier.mp4".into());
    complete.show().unwrap();
    super::update_task_windows(
        finished.clone(),
        PresenterRuntimeSettings::default(),
        "",
        &hud,
        &complete.as_weak(),
        &Default::default(),
        &Default::default(),
        None,
    );
    assert!(complete.window().is_visible());
    assert_eq!(complete.get_task_id().as_str(), "late-finish");
    assert_eq!(complete.get_filename().as_str(), "bonus.mp4");
    assert_eq!(complete.get_power_seconds(), 180);
    assert_eq!(complete.get_power_action_label().as_str(), "关机");
    assert_eq!(complete.get_power_hint().as_str(), "关机 将在 180 秒后执行");
    complete.hide().unwrap();

    // When no power countdown is active, power properties stay clear.
    let plain = CompleteWindow::new().unwrap();
    apply_completed_snapshot_to_toast(&plain, &finished);
    assert_eq!(plain.get_power_seconds(), 0);
    assert_eq!(plain.get_power_hint().as_str(), "");

    // CompleteWindow auto-dismiss holds while busy, hovered, or showing power countdown.
    assert!(!super::should_hold_complete_toast(false, 0, "", false));
    assert!(super::should_hold_complete_toast(true, 0, "", false));
    assert!(super::should_hold_complete_toast(false, 180, "", false));
    assert!(super::should_hold_complete_toast(
        false,
        0,
        "关机 将在 180 秒后执行",
        false
    ));
    assert!(super::should_hold_complete_toast(false, 0, "", true));
}

#[cfg(windows)]
#[test]
fn frameless_window_proc_strips_ws_caption_and_ignores_null_stylestruct() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, STYLESTRUCT, WM_STYLECHANGING, WS_CAPTION, WS_POPUP, WS_VISIBLE,
    };
    let mut style = STYLESTRUCT {
        styleOld: WS_POPUP,
        styleNew: WS_POPUP | WS_VISIBLE | WS_CAPTION,
    };
    let rc = unsafe {
        super::frameless_window_proc(
            std::ptr::null_mut(),
            WM_STYLECHANGING,
            GWL_STYLE as usize,
            std::ptr::from_mut(&mut style) as isize,
            1,
            0,
        )
    };
    assert_eq!(rc, 0);
    assert_eq!(style.styleNew, WS_POPUP | WS_VISIBLE);

    // Synthetic WM_STYLECHANGING with a null lparam must not dereference null.
    let null_rc = unsafe {
        super::frameless_window_proc(
            std::ptr::null_mut(),
            WM_STYLECHANGING,
            GWL_STYLE as usize,
            0,
            1,
            0,
        )
    };
    assert_eq!(null_rc, 0);
}

#[test]
fn confirm_more_keeps_edits_until_explicit_editor_transfer_and_guards_local_payload() {
    use hls_client::{ResourceKind, ResourceOffer};
    use slint::ComponentHandle;
    use std::{collections::VecDeque, sync::Mutex};

    crate::offscreen::OffscreenPlatform::init_test();
    let confirm = super::ConfirmWindow::new().unwrap();
    let settings = Mutex::new(super::PresenterSettings {
        queue_profiles: crate::queue_editor::ordered_profiles(&[
            hls_client::QueueProfile::default(),
            hls_client::QueueProfile {
                id: "vip".into(),
                name: "高速优先".into(),
                priority: -10,
                ..Default::default()
            },
        ]),
        ..Default::default()
    });

    // 1. Local browser-completed payload (local_source_path.is_some()) is rejected early
    // without popping pending or clearing active_handoff.
    let local_offer = ResourceOffer {
        handoff_id: "h-local".into(),
        url: "https://example.test/done.zip".into(),
        local_source_path: Some(r"C:\Temp\done.zip.crdownload".into()),
        ..Default::default()
    };
    let pending = Mutex::new(VecDeque::from([local_offer]));
    let active = Mutex::new(Some("h-local".to_string()));
    confirm.set_is_local_payload(true);
    assert!(
        super::take_offer_for_workbench_editor(&confirm, &pending, &active, &settings).is_none()
    );
    assert_eq!(pending.lock().unwrap().len(), 1);
    assert_eq!(active.lock().unwrap().as_deref(), Some("h-local"));

    // Even if is_local_payload UI flag wasn't set yet, local_source_path.is_some() blocks it.
    confirm.set_is_local_payload(false);
    assert!(
        super::take_offer_for_workbench_editor(&confirm, &pending, &active, &settings).is_none()
    );
    assert_eq!(pending.lock().unwrap().len(), 1);

    // 2. Remote HTTP/HLS handoff transfers cleanly out of ConfirmWindow pending queue,
    // clears active_handoff, and preserves user-edited filename/dir/queue.
    let first = ResourceOffer {
        handoff_id: "h-remote-1".into(),
        url: "https://cdn.example.test/video.m3u8".into(),
        resource_kind: ResourceKind::Hls,
        ..Default::default()
    };
    let second = ResourceOffer {
        handoff_id: "h-remote-2".into(),
        url: "https://cdn.example.test/next.mp4".into(),
        ..Default::default()
    };
    let pending = Mutex::new(VecDeque::from([first.clone(), second]));
    let active = Mutex::new(Some("h-remote-1".to_string()));
    confirm.set_filename("custom-lecture.mp4".into());
    confirm.set_download_dir(r"  D:\Courses  ".into());
    confirm.set_queue_index(0); // "vip" after priority ordering

    let compact = confirm.get_dialog_height();
    confirm
        .window()
        .set_size(slint::LogicalSize::new(520.0, compact));
    super::toggle_confirm_details(&confirm);
    assert!(confirm.get_details_expanded());
    assert!(confirm.get_dialog_height() > compact);
    confirm.set_suppress_site_kind(true);
    super::toggle_confirm_details(&confirm);
    assert!(!confirm.get_details_expanded());
    assert_eq!(confirm.get_dialog_height(), compact);
    assert!(confirm.get_suppress_site_kind());
    assert_eq!(pending.lock().unwrap().len(), 2);
    assert_eq!(active.lock().unwrap().as_deref(), Some("h-remote-1"));

    let (taken_offer, filename, dir, queue_id) =
        super::take_offer_for_workbench_editor(&confirm, &pending, &active, &settings)
            .expect("not local")
            .expect("front offer present");
    assert_eq!(taken_offer.handoff_id, "h-remote-1");
    assert_eq!(filename, "custom-lecture.mp4");
    assert_eq!(dir, r"D:\Courses");
    assert_eq!(queue_id, "vip");
    assert!(active.lock().unwrap().is_none());
    let remaining: Vec<String> = pending
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.handoff_id.clone())
        .collect();
    assert_eq!(remaining, vec!["h-remote-2"]);
}

#[test]
fn power_countdown_syncs_across_complete_toast_and_workbench_and_clears_stale_hints() {
    use hls_client::TaskSnapshot;
    use slint::ComponentHandle;
    use std::{cell::RefCell, rc::Rc};

    crate::offscreen::OffscreenPlatform::init_test();
    let complete = super::CompleteWindow::new().unwrap();
    let workbench = crate::workbench::Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let shown_at = Rc::new(std::cell::Cell::new(None));
    let confirm = super::ConfirmWindow::new().unwrap();
    let (results, _rx) = std::sync::mpsc::channel();
    super::bind_complete_commands(
        &complete,
        &confirm,
        &Rc::new(RefCell::new(None)),
        &shown_at,
        &Rc::new(RefCell::new(None)),
        &Rc::new(RefCell::new(PresenterRuntimeSettings::default())),
        &results,
    );

    // Stale power_hint at 0s is cleared by apply_completed_snapshot_to_toast, while >0s stays.
    complete.set_power_seconds(0);
    complete.set_power_hint("关机 将在 0 秒后执行".into());
    complete.set_power_action_label("关机".into());
    let finished = TaskSnapshot {
        task_id: "t-done".into(),
        filename: "episode.mp4".into(),
        status: "completed".into(),
        downloaded_bytes: 1024,
        ..Default::default()
    };
    super::apply_completed_snapshot_to_toast(&complete, &finished);
    assert_eq!(complete.get_power_hint().as_str(), "");
    assert_eq!(complete.get_power_action_label().as_str(), "");
    assert_eq!(complete.get_power_seconds(), 0);

    // Active countdown syncs cancel_power -> clears both CompleteWindow and Workbench banner!
    workbench.window.set_power_action_pending(true);
    complete.set_task_id("t-done".into());
    complete.set_power_hint("关机 将在 45 秒后执行".into());
    complete.set_power_action_label("关机".into());
    complete.set_power_seconds(45);
    complete.set_pending_action("open_file".into());
    complete.set_action_generation(1);
    complete.set_action_busy(true);
    assert!(super::has_active_power_countdown(&complete));

    // Opening the file does not stop the scheduled power action.
    complete.show().unwrap();
    complete.invoke_command("hide_complete".into());
    assert!(complete.window().is_visible());
    assert!(complete.get_opening_file());
    super::apply_complete_command_result(
        &complete,
        Some(&workbench),
        &shown_at,
        true,
        super::CompleteCommandResult {
            generation: 1,
            cancel_power: false,
            confirm_power: false,
            task_id: Some("t-done".into()),
            result: Ok(()),
        },
    );
    assert!(complete.window().is_visible());
    assert!(!complete.get_action_busy());
    assert!(workbench.window.get_power_action_pending());
    assert_eq!(complete.get_power_seconds(), 45);
    complete.set_pending_action("cancel_power".into());
    complete.set_action_generation(2);
    complete.set_action_busy(true);
    super::apply_complete_command_result(
        &complete,
        Some(&workbench),
        &shown_at,
        true,
        super::CompleteCommandResult {
            generation: 1,
            cancel_power: false,
            confirm_power: false,
            task_id: Some("t-done".into()),
            result: Err("late open result".into()),
        },
    );
    assert!(complete.get_action_busy());
    assert!(complete.get_action_text().is_empty());

    super::apply_complete_command_result(
        &complete,
        Some(&workbench),
        &shown_at,
        true,
        super::CompleteCommandResult {
            generation: 2,
            cancel_power: true,
            confirm_power: false,
            task_id: Some("t-done".into()),
            result: Ok(()),
        },
    );
    assert!(!complete.get_action_busy());
    assert!(!super::has_active_power_countdown(&complete));
    assert!(!workbench.window.get_power_action_pending());
    assert!(
        shown_at.get().is_some(),
        "retains completion toast timer when task_id is non-empty and show_complete is true"
    );
    // 取消关机成功后又点了打开目录，迟到的打开文件回执不能关闭新操作。
    complete.set_action_generation(3);
    complete.set_pending_action("open_folder".into());
    complete.set_action_busy(true);
    super::apply_complete_command_result(
        &complete,
        Some(&workbench),
        &shown_at,
        true,
        super::CompleteCommandResult {
            generation: 1,
            cancel_power: false,
            confirm_power: false,
            task_id: Some("t-done".into()),
            result: Ok(()),
        },
    );
    assert!(complete.get_action_busy());
    assert!(complete.window().is_visible());
    complete.set_action_busy(false);
    complete.invoke_command("hide_complete".into());
    assert!(!complete.window().is_visible());
    assert!(shown_at.get().is_none());

    complete.set_task_id("".into());
    complete.set_power_hint("睡眠 将在 30 秒后执行".into());
    complete.set_power_action_label("睡眠".into());
    complete.set_power_seconds(30);
    super::clear_complete_power_state(&complete, &shown_at, true);
    assert!(!super::has_active_power_countdown(&complete));
    assert!(
        shown_at.get().is_none(),
        "empty task_id hides toast and clears shown_at when countdown ends"
    );
    workbench.window.hide().unwrap();
}

#[test]
fn hud_task_action_generation_guard_blocks_stale_pause_reply_and_update_install_opens_workbench() {
    use hls_client::{CoreEvent, EventEnvelope, TaskSnapshot};
    use slint::ComponentHandle;
    use std::sync::Mutex;

    crate::offscreen::OffscreenPlatform::init_test();
    let progress = super::ProgressWindow::new().unwrap();
    let active_hud = Mutex::new(super::ActiveTaskHud::default());
    let rendered_hud_task = Mutex::new(None);
    let hud_action_gen = std::sync::atomic::AtomicU64::new(0);

    let mut snap = TaskSnapshot {
        task_id: "task-race".into(),
        filename: "ubuntu.iso".into(),
        status: "downloading".into(),
        ..Default::default()
    };
    active_hud.lock().unwrap().observe(snap.clone());
    super::reset_progress_action_for_new_task(
        &progress.as_weak(),
        &rendered_hud_task,
        &hud_action_gen,
        "task-race",
    );

    // Action 1 ("pause") starts at gen = 2.
    let pause_gen = hud_action_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    active_hud.lock().unwrap().mark_pause_requested("task-race");
    progress.set_action_busy(true);
    progress.set_pending_action("pause".into());
    progress.set_action_text("正在暂停…".into());

    // TaskUpdated(paused) unlocks action_busy before Action 1's RPC reply arrives.
    snap.status = "paused".into();
    active_hud.lock().unwrap().observe(snap);
    super::render_progress_hud(
        &progress.as_weak(),
        super::PresenterRuntimeSettings {
            show_progress: true,
            ..Default::default()
        },
        &active_hud.lock().unwrap().current_snapshot().unwrap(),
        (1, 1),
        "",
        None,
        None,
    );
    assert!(!progress.get_action_busy());
    assert_eq!(progress.get_pending_action().as_str(), "");

    // User immediately clicks Action 2 ("resume") at gen = 3.
    let resume_gen = hud_action_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    progress.set_action_busy(true);
    progress.set_pending_action("resume".into());
    progress.set_action_text("正在继续…".into());

    // Late RPC completion for Action 1 ("pause", pause_gen) must NOT clobber Action 2!
    super::apply_hud_task_action_result(
        &progress,
        &active_hud,
        &rendered_hud_task,
        &hud_action_gen,
        pause_gen,
        "task-race",
        "pause",
        Ok(()),
    );
    assert!(progress.get_action_busy());
    assert_eq!(progress.get_action_text().as_str(), "正在继续…");

    // Matching Action 2 ("resume", resume_gen) settles cleanly.
    super::apply_hud_task_action_result(
        &progress,
        &active_hud,
        &rendered_hud_task,
        &hud_action_gen,
        resume_gen,
        "task-race",
        "resume",
        Ok(()),
    );
    assert!(!progress.get_action_busy());
    assert_eq!(progress.get_action_text().as_str(), "");

    // M9-1: UpdateInstallResult triggers Workbench auto-instantiation and routes into SystemTools.
    let install_failed = CoreEvent::UpdateInstallResult {
        latest: "10.2.0".into(),
        status: "failed".into(),
        exit_code: 1,
        message: "安装程序退出码异常".into(),
        install_log: r"C:\Temp\update.log".into(),
    };
    assert!(super::should_auto_open_workbench(
        true,
        true,
        &install_failed
    ));
    assert!(!super::should_auto_open_workbench(
        true,
        false,
        &install_failed
    ));
    let workbench = crate::workbench::Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.apply(&EventEnvelope {
        sequence: 88,
        event: install_failed,
    });
    assert!(
        !workbench.ready_to_release(),
        "SystemTools update dialog keeps newly instantiated Workbench alive to surface install failure"
    );
    workbench.window.hide().unwrap();
}

#[test]
fn show_next_offer_offloads_ipc_without_blocking_ui_and_preserves_order() {
    use hls_client::{ResourceKind, ResourceOffer};
    use slint::ComponentHandle;
    use std::{
        collections::{HashMap, HashSet, VecDeque},
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc, Mutex,
        },
        time::{Duration, Instant},
    };

    crate::offscreen::OffscreenPlatform::init_test();
    let confirm = super::ConfirmWindow::new().unwrap();
    let (entered_claim, claim_started) = mpsc::channel();
    let (release_claim, wait_claim) = mpsc::channel();
    let (outcomes_tx, outcomes_rx) = mpsc::channel();
    let seen_jobs = Arc::new(Mutex::new(Vec::new()));
    let seen_jobs_log = Arc::clone(&seen_jobs);

    let worker_tx = spawn_offer_present_worker(
        move |job| {
            seen_jobs_log.lock().unwrap().push(job.clone());
            match job {
                super::OfferPresentJob::Claim { ref handoff_id } if handoff_id == "h-slow" => {
                    let _ = entered_claim.send(());
                    let _ = wait_claim.recv();
                    Some(super::OfferPresentOutcome::Claimed {
                        handoff_id: handoff_id.clone(),
                    })
                }
                super::OfferPresentJob::Claim { ref handoff_id } if handoff_id == "h-stale" => {
                    let restored_next = ResourceOffer {
                        handoff_id: "h-after-stale".into(),
                        url: "https://cdn.example.test/recovered.mp4".into(),
                        filename: "recovered.mp4".into(),
                        resource_kind: ResourceKind::File,
                        ..Default::default()
                    };
                    Some(super::OfferPresentOutcome::ClaimFailed {
                        handoff_id: handoff_id.clone(),
                        restored: Some((VecDeque::from([restored_next]), HashMap::new())),
                    })
                }
                super::OfferPresentJob::Claim { handoff_id } => {
                    Some(super::OfferPresentOutcome::Claimed { handoff_id })
                }
                super::OfferPresentJob::Report { .. }
                | super::OfferPresentJob::TransferToWorkbench { .. } => None,
            }
        },
        move |outcome| outcomes_tx.send(outcome).is_ok(),
    );

    let first = ResourceOffer {
        handoff_id: "h-slow".into(),
        url: "https://cdn.example.test/lecture-1.mp4".into(),
        filename: "lecture-1.mp4".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let second = ResourceOffer {
        handoff_id: "h-second".into(),
        url: "https://cdn.example.test/lecture-2.mp4".into(),
        filename: "lecture-2.mp4".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    };
    let state = super::EventLoopState {
        pending: Arc::new(Mutex::new(VecDeque::from([first]))),
        active_handoff: Arc::new(Mutex::new(None)),
        claiming_handoff: Arc::new(Mutex::new(None)),
        offer_worker: worker_tx,
        presenter_settings: Arc::new(Mutex::new(super::PresenterSettings {
            download_dir: r"D:\Downloads".into(),
            category_archive: r"D:\Archives".into(),
            ..Default::default()
        })),
        known_tasks: Arc::new(Mutex::new(KnownTasks::default())),
        known_task_variants: Arc::new(Mutex::new(HashMap::new())),
        quick_failed: Arc::new(Mutex::new(HashSet::new())),
        confirm_dir_overridden: Arc::new(AtomicBool::new(false)),
        core_online: Arc::new(AtomicBool::new(true)),
        core_revive_in_flight: Arc::new(AtomicBool::new(false)),
        disk_space_probe: super::ConfirmDiskSpaceProbe::noop(),
        browser_connected: Arc::new(AtomicBool::new(true)),
        allow_cold_quick_hud: false,
    };

    // 1. show_next_offer returns immediately on the UI thread while background Claim is blocked!
    let started_at = Instant::now();
    super::show_next_offer(&confirm.as_weak(), &state);
    assert!(started_at.elapsed() < Duration::from_millis(200));
    claim_started.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        state.claiming_handoff.lock().unwrap().as_deref(),
        Some("h-slow")
    );
    assert!(state.active_handoff.lock().unwrap().is_none());

    // Duplicate show_next_offer while Claim("h-slow") is in flight does NOT enqueue another Claim!
    super::show_next_offer(&confirm.as_weak(), &state);
    assert_eq!(seen_jobs.lock().unwrap().len(), 1);

    // Release blocked Claim -> apply outcome on UI thread -> ConfirmWindow shows "lecture-1.mp4"
    // and enqueues Phase 2 Report!
    release_claim.send(()).unwrap();
    let outcome1 = outcomes_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    super::apply_offer_present_outcome(&confirm.as_weak(), &state, outcome1);
    assert!(state.claiming_handoff.lock().unwrap().is_none());
    assert_eq!(
        state.active_handoff.lock().unwrap().as_deref(),
        Some("h-slow")
    );
    assert_eq!(confirm.get_filename().as_str(), "lecture-1.mp4");
    assert!(confirm.get_remaining().is_empty());

    // 分类切换需要读取目录和判重设置，不能在持有同一把锁时再次读取。
    super::bind_confirm_commands(&confirm, &state, &Default::default());
    super::set_confirm_issue(&confirm, "目录不可用", [("选择", "browse"), ("", "")]);
    confirm.invoke_command("category:archive".into());
    assert_eq!(confirm.get_download_dir().as_str(), r"D:\Archives");
    assert!(confirm.get_error_text().is_empty());
    assert!(confirm.get_error_primary_command().is_empty());
    super::set_confirm_issue(&confirm, "文件名无效", [("修正", "fix_name"), ("", "")]);
    confirm.set_filename("edited.mp4".into());
    confirm.invoke_command("filename_edited".into());
    assert_eq!(confirm.get_category().as_str(), "archive");
    assert!(confirm.get_error_text().is_empty());
    assert_eq!(
        confirm.get_save_preview().as_str(),
        r"D:\Archives\edited.mp4"
    );

    // 等待时新增和撤回其他请求，只更新计数，保留用户输入和展开状态。
    confirm.set_details_expanded(true);
    state.pending.lock().unwrap().push_back(second);
    super::show_next_offer(&confirm.as_weak(), &state);
    assert_eq!(confirm.get_remaining().as_str(), "后面还有 1 个");
    assert_eq!(confirm.get_filename().as_str(), "edited.mp4");
    assert!(confirm.get_details_expanded());
    super::resolve_handoff_in_state(&state, "h-second", None);
    super::show_next_offer(&confirm.as_weak(), &state);
    assert!(confirm.get_remaining().is_empty());

    // 连续确认只在交接认领期间隐藏旧表单，下一项按原位置布局。
    state.pending.lock().unwrap().push_back(ResourceOffer {
        handoff_id: "h-next".into(),
        filename: "next.mp4".into(),
        resource_kind: ResourceKind::File,
        ..Default::default()
    });
    super::resolve_handoff_in_state(&state, "h-slow", Some("task-1"));
    super::show_next_offer(&confirm.as_weak(), &state);
    assert!(confirm.get_continuing_queue());
    assert!(!confirm.window().is_visible());
    let next = outcomes_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    super::apply_offer_present_outcome(&confirm.as_weak(), &state, next);
    assert_eq!(confirm.get_filename().as_str(), "next.mp4");
    confirm.set_filename("next.zip".into());
    confirm.invoke_command("filename_edited".into());
    assert_eq!(confirm.get_category().as_str(), "archive");
    assert!(!confirm.get_details_expanded());
    assert!(!confirm.get_continuing_queue());

    // 2. If the next offer is resolved before its Claim outcome, do not pop a zombie dialog.
    state.pending.lock().unwrap().push_back(ResourceOffer {
        handoff_id: "h-removed".into(),
        ..Default::default()
    });
    super::resolve_handoff_in_state(&state, "h-next", None);
    super::show_next_offer(&confirm.as_weak(), &state);
    let outcome2 = outcomes_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    super::resolve_handoff_in_state(&state, "h-removed", None);
    super::apply_offer_present_outcome(&confirm.as_weak(), &state, outcome2);
    assert!(state.active_handoff.lock().unwrap().is_none());
    assert!(!confirm.window().is_visible());
    assert!(!confirm.get_continuing_queue());

    // 3. ClaimFailed with restored queue replaces stale front item and immediately claims "h-after-stale".
    state.pending.lock().unwrap().push_back(ResourceOffer {
        handoff_id: "h-stale".into(),
        url: "https://cdn.example.test/stale.mp4".into(),
        filename: "stale.mp4".into(),
        ..Default::default()
    });
    super::show_next_offer(&confirm.as_weak(), &state);
    let failed_outcome = outcomes_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    super::apply_offer_present_outcome(&confirm.as_weak(), &state, failed_outcome);
    let recovered_outcome = outcomes_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    super::apply_offer_present_outcome(&confirm.as_weak(), &state, recovered_outcome);
    assert_eq!(
        state.active_handoff.lock().unwrap().as_deref(),
        Some("h-after-stale")
    );
    assert_eq!(confirm.get_filename().as_str(), "recovered.mp4");
    let _ = confirm.hide();
    let _ = Ordering::Relaxed;
}

#[test]
fn event_loop_forwards_handoff_resolved_to_workbench_closing_editor_without_duplicates() {
    use hls_client::{CoreEvent, EventEnvelope, ResourceKind, ResourceOffer};
    use slint::ComponentHandle;
    use std::{
        collections::{HashMap, HashSet, VecDeque},
        sync::{atomic::AtomicBool, mpsc, Arc, Mutex},
    };

    crate::offscreen::OffscreenPlatform::init_test();
    let confirm = super::ConfirmWindow::new().unwrap();
    let workbench = crate::workbench::Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    let (worker_tx, _worker_rx) = mpsc::channel();
    let offer = ResourceOffer {
        handoff_id: "h-ext-cancel".into(),
        url: "https://cdn.example.test/live.m3u8".into(),
        resource_kind: ResourceKind::Hls,
        preferred_variant_id: "v1080".into(),
        preferred_height: 1080,
        ..Default::default()
    };
    workbench.open_editor_from_offer(&offer, "live.mp4", "D:/Media", "default");

    let state = super::EventLoopState {
        pending: Arc::new(Mutex::new(VecDeque::from([offer]))),
        active_handoff: Arc::new(Mutex::new(None)),
        claiming_handoff: Arc::new(Mutex::new(None)),
        offer_worker: worker_tx,
        presenter_settings: Arc::new(Mutex::new(super::PresenterSettings::default())),
        known_tasks: Arc::new(Mutex::new(KnownTasks::default())),
        known_task_variants: Arc::new(Mutex::new(HashMap::new())),
        quick_failed: Arc::new(Mutex::new(HashSet::from(["h-ext-cancel".to_owned()]))),
        confirm_dir_overridden: Arc::new(AtomicBool::new(false)),
        core_online: Arc::new(AtomicBool::new(true)),
        core_revive_in_flight: Arc::new(AtomicBool::new(false)),
        disk_space_probe: super::ConfirmDiskSpaceProbe::noop(),
        browser_connected: Arc::new(AtomicBool::new(true)),
        allow_cold_quick_hud: false,
    };

    let mut batched = Vec::new();
    let mut shutting_down = false;
    let resolved_env = EventEnvelope {
        sequence: 55,
        event: CoreEvent::HandoffResolved {
            handoff_id: "h-ext-cancel".into(),
            task_id: Some("task-1080".into()),
        },
    };
    assert!(super::route_event_loop_envelope(
        resolved_env.clone(),
        &state,
        &mut batched,
        &mut shutting_down,
        |cb| {
            cb(confirm.clone_strong());
            true
        }
    ));
    assert!(!shutting_down);
    assert!(state.pending.lock().unwrap().is_empty());
    assert!(!state.quick_failed.lock().unwrap().contains("h-ext-cancel"));
    assert!(state
        .known_task_variants
        .lock()
        .unwrap()
        .contains_key("task-1080"));
    assert_eq!(
        batched.len(),
        1,
        "HandoffResolved must be forwarded in batched for Workbench"
    );
    assert!(matches!(
        batched[0].event,
        CoreEvent::HandoffResolved { ref handoff_id, .. } if handoff_id == "h-ext-cancel"
    ));

    // Applying forwarded batch to Workbench closes open TaskEditorWindow; duplicate delivery is a safe no-op.
    workbench.apply(&batched[0]);
    workbench.apply(&resolved_env);
    workbench.window.hide().unwrap();
}

#[test]
fn core_resync_respects_workbench_visible_without_popping_progress_hud_over_workbench() {
    use hls_client::TaskSnapshot;
    use slint::ComponentHandle;

    crate::offscreen::OffscreenPlatform::init_test();
    let progress = super::ProgressWindow::new().unwrap();
    let workbench = crate::workbench::Workbench::new(Vec::new(), 1, false, true, true).unwrap();
    workbench.window.show().unwrap();
    assert!(workbench.window.window().is_visible());

    let active_task = TaskSnapshot {
        task_id: "resync-active-1".into(),
        filename: "course.mp4".into(),
        status: "downloading".into(),
        downloaded_bytes: 1024,
        total_bytes: Some(4096),
        speed_bytes_per_sec: 512,
        ..Default::default()
    };
    let hud = super::ProgressHud::new(progress.as_weak(), None);
    let base_runtime = super::PresenterRuntimeSettings {
        show_progress: true,
        ..Default::default()
    };

    // While Workbench is visible, resync reconciles HUD state without showing ProgressWindow!
    super::resync_progress_hud(
        &hud,
        base_runtime,
        Some(&workbench),
        std::slice::from_ref(&active_task),
        r"D:\Downloads",
    );
    assert_eq!(progress.get_filename().as_str(), "course.mp4");
    assert!(
        !progress.window().is_visible(),
        "on_core_resynced must not pop ProgressWindow on top of visible Workbench"
    );
    workbench.window.hide().unwrap();
}

#[test]
fn offline_core_auto_revives_once_on_explicit_workbench_and_respects_user_shutdown() {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc,
    };
    use std::time::Duration;

    // 1. User-shutdown quit predicate exits Presenter only when marker is active AND no revive is running.
    assert!(super::should_quit_for_user_shutdown(true, false));
    assert!(!super::should_quit_for_user_shutdown(false, false));
    assert!(!super::should_quit_for_user_shutdown(true, true));
    assert!(!super::should_quit_for_user_shutdown(false, true));

    let core_online = AtomicBool::new(false);
    let revive_in_flight = Arc::new(AtomicBool::new(false));
    let revive_calls = Arc::new(AtomicUsize::new(0));

    // 2. Non-explicit open or active user-shutdown or online Core does NOT spawn revive.
    assert!(!super::maybe_revive_offline_core(
        false,
        &core_online,
        &revive_in_flight,
        || false,
        || Ok(()),
        |_| {},
    ));
    assert!(!super::maybe_revive_offline_core(
        true,
        &core_online,
        &revive_in_flight,
        || true,
        || Ok(()),
        |_| {},
    ));
    core_online.store(true, Ordering::Release);
    assert!(!super::maybe_revive_offline_core(
        true,
        &core_online,
        &revive_in_flight,
        || false,
        || Ok(()),
        |_| {},
    ));

    // 3. Offline Core + explicit workbench open spawns background revive and coalesces concurrent clicks.
    core_online.store(false, Ordering::Release);
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let calls_first = Arc::clone(&revive_calls);
    assert!(super::maybe_revive_offline_core(
        true,
        &core_online,
        &revive_in_flight,
        || false,
        move || {
            calls_first.fetch_add(1, Ordering::SeqCst);
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            Ok(())
        },
        move |res| {
            let _ = done_tx.send(res);
        },
    ));
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(revive_in_flight.load(Ordering::Acquire));

    // Concurrent double-click while revive is in flight coalesces cleanly without spawning a second thread.
    let calls_second = Arc::clone(&revive_calls);
    assert!(!super::maybe_revive_offline_core(
        true,
        &core_online,
        &revive_in_flight,
        || false,
        move || {
            calls_second.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |_| {},
    ));
    assert_eq!(revive_calls.load(Ordering::SeqCst), 1);

    // Once the revive finishes, `core_revive_in_flight` clears so a subsequent crash can revive again.
    release_tx.send(()).unwrap();
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while revive_in_flight.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!revive_in_flight.load(Ordering::Acquire));

    let (second_done_tx, second_done_rx) = mpsc::channel();
    let calls_third = Arc::clone(&revive_calls);
    assert!(super::maybe_revive_offline_core(
        true,
        &core_online,
        &revive_in_flight,
        || false,
        move || {
            calls_third.fetch_add(1, Ordering::SeqCst);
            Err("engine missing".into())
        },
        move |res| {
            let _ = second_done_tx.send(res);
        },
    ));
    assert_eq!(
        second_done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Err("engine missing".to_owned())
    );
    assert_eq!(revive_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn confirm_disk_space_probe_runs_off_ui_thread_coalesces_latest_and_drops_stale_generations() {
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    crate::offscreen::OffscreenPlatform::init_test();
    let confirm = super::ConfirmWindow::new().unwrap();

    let (slow_entered_tx, slow_entered_rx) = mpsc::channel();
    let (slow_release_tx, slow_release_rx) = mpsc::channel();
    let (published_tx, published_rx) = mpsc::channel();
    let queried_dirs = Arc::new(Mutex::new(Vec::new()));
    let queried_log = Arc::clone(&queried_dirs);
    let gib = 1024_u64 * 1024 * 1024;

    let probe = super::ConfirmDiskSpaceProbe::spawn(
        move |dir| {
            queried_log.lock().unwrap().push(dir.to_owned());
            match dir {
                r"\\slow-nas\share" => {
                    let _ = slow_entered_tx.send(());
                    let _ = slow_release_rx.recv();
                    Some(500 * gib)
                }
                r"D:\FastSSD" => Some(10 * gib),
                _ => None,
            }
        },
        move |generation_ref, gen, status| {
            published_tx
                .send((Arc::clone(generation_ref), gen, status))
                .is_ok()
        },
    );

    // Pre-populate a hint from an earlier local folder, then switch to a slow UNC path:
    // UI thread clears stale hint immediately and returns without waiting on SMB I/O!
    confirm.set_free_space_hint("磁盘可用 186.4 GB".into());
    confirm.set_free_space_low(false);
    confirm.set_download_dir(r"\\slow-nas\share".into());
    let started = Instant::now();
    let gen1 = probe.request(&confirm, 2 * gib, false);
    assert!(started.elapsed() < Duration::from_millis(100));
    assert_eq!(gen1, 1);
    assert_eq!(confirm.get_free_space_hint().as_str(), "");
    assert!(!confirm.get_free_space_low());

    slow_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap();

    // While gen=1 (`\\slow-nas\share`) is blocked, user types intermediate UNC fragments
    // and settles on `D:\FastSSD` with expected_size = 20 GiB (low space!).
    confirm.set_download_dir(r"\\slow-nas\skipped-1".into());
    let gen2 = probe.request(&confirm, 2 * gib, false);
    confirm.set_download_dir(r"\\slow-nas\skipped-2".into());
    let gen3 = probe.request(&confirm, 2 * gib, false);
    confirm.set_download_dir(r"D:\FastSSD".into());
    let gen4 = probe.request(&confirm, 20 * gib, false);
    assert_eq!((gen2, gen3, gen4), (2, 3, 4));

    // Release gen=1: worker must discard stale gen=1 (without publishing it) and jump straight
    // to latest slot gen=4 (`D:\FastSSD`), completely skipping `skipped-1` and `skipped-2`!
    slow_release_tx.send(()).unwrap();
    let (gen_ref, published_gen, status4) =
        published_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(published_gen, 4);
    assert_eq!(
        *queried_dirs.lock().unwrap(),
        vec![r"\\slow-nas\share".to_owned(), r"D:\FastSSD".to_owned()]
    );

    if gen_ref.load(std::sync::atomic::Ordering::Acquire) == published_gen {
        super::apply_confirm_disk_space_status(&confirm, status4);
    }
    assert!(confirm.get_free_space_low());
    assert!(confirm
        .get_free_space_hint()
        .starts_with("磁盘剩余空间不足"));

    // Editing filename in the same directory does NOT blank the current hint while probing,
    // whereas `force_clear = true` (new offer) clears immediately and bumps generation so
    // any late UI callback from gen=4 is ignored.
    let gen5 = probe.request(&confirm, 1024, false);
    assert_eq!(gen5, 5);
    assert!(!confirm.get_free_space_hint().is_empty());
    let (_, published_gen5, status5) = published_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(published_gen5, 5);
    if gen_ref.load(std::sync::atomic::Ordering::Acquire) == published_gen5 {
        super::apply_confirm_disk_space_status(&confirm, status5);
    }
    assert!(!confirm.get_free_space_low());
    assert_eq!(confirm.get_free_space_hint().as_str(), "磁盘可用 10.0 GB");

    // Unreachable directory resolves to None and clears hint.
    confirm.set_download_dir(r"\\offline-host\missing".into());
    let gen6 = probe.request(&confirm, 1024, false);
    let (_, published_gen6, status6) = published_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(published_gen6, gen6);
    assert!(status6.is_none());
    super::apply_confirm_disk_space_status(&confirm, status6);
    assert_eq!(confirm.get_free_space_hint().as_str(), "");
    assert!(!confirm.get_free_space_low());
}

#[test]
fn cold_quick_download_hud_wakeup_recovers_recent_instant_completions_and_ignores_stale_history() {
    use hls_client::TaskSnapshot;

    let now_ms = 500_000_u64;
    let encoded = vec![
        serde_json::json!({
            "id": "h-recent-quick",
            "status": "accepted",
            "presentation": "quick_accepted",
            "task_id": "task-recent-quick",
            "created_at_ms": now_ms - 1_500,
            "offer": {
                "handoff_id": "h-recent-quick",
                "url": "https://cdn.test/tiny.zip",
                "resource_kind": "file"
            }
        })
        .to_string(),
        serde_json::json!({
            "id": "h-old-quick",
            "status": "accepted",
            "presentation": "quick_accepted",
            "task_id": "task-old-quick",
            "created_at_ms": now_ms - 60_000,
            "offer": {
                "handoff_id": "h-old-quick",
                "url": "https://cdn.test/old.zip",
                "resource_kind": "file"
            }
        })
        .to_string(),
        serde_json::json!({
            "id": "h-normal-confirm",
            "status": "accepted",
            "presentation": "presented",
            "task_id": "task-normal",
            "created_at_ms": now_ms - 500,
            "offer": {
                "handoff_id": "h-normal-confirm",
                "url": "https://cdn.test/normal.zip",
                "resource_kind": "file"
            }
        })
        .to_string(),
    ];

    let (pending, _variants, recent_quick_ids) = super::decode_handoff_state_at(encoded, now_ms);
    assert!(pending.is_empty());
    assert!(recent_quick_ids.contains("task-recent-quick"));
    assert!(!recent_quick_ids.contains("task-old-quick"));
    assert!(!recent_quick_ids.contains("task-normal"));

    let tasks = vec![
        TaskSnapshot {
            task_id: "task-active".into(),
            filename: "active.zip".into(),
            status: "downloading".into(),
            downloaded_bytes: 512,
            ..Default::default()
        },
        TaskSnapshot {
            task_id: "task-recent-quick".into(),
            filename: "tiny.zip".into(),
            status: "completed".into(),
            downloaded_bytes: 2048,
            ..Default::default()
        },
        TaskSnapshot {
            task_id: "task-old-quick".into(),
            filename: "old.zip".into(),
            status: "completed".into(),
            downloaded_bytes: 2048,
            ..Default::default()
        },
        TaskSnapshot {
            task_id: "task-normal".into(),
            filename: "normal.zip".into(),
            status: "completed".into(),
            downloaded_bytes: 2048,
            ..Default::default()
        },
    ];
    let recovered = super::recent_quick_completed_tasks_for_cold_hud(&tasks, &recent_quick_ids);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].task_id, "task-recent-quick");
    let already_notified = super::already_completed_task_ids(&tasks, &recent_quick_ids);
    assert!(already_notified.contains("task-old-quick"));
    assert!(already_notified.contains("task-normal"));
    assert!(!already_notified.contains("task-recent-quick"));
    assert!(!already_notified.contains("task-active"));

    // Event-loop snapshot replay (`W2-A1`): recovers both active tasks AND recent quick-completed
    // tasks that finished between `initial_client` snapshot and `event_loop` connect, while
    // suppressing cold completion popups on explicit `--workbench` launch.
    let hud_replay = super::snapshot_replay_envelopes(tasks.clone(), 42, &recent_quick_ids, true);
    let hud_ids: Vec<_> = hud_replay
        .iter()
        .filter_map(|env| match &env.event {
            hls_client::CoreEvent::TaskUpdated { snapshot } => Some(snapshot.task_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(hud_ids, vec!["task-active", "task-recent-quick"]);

    let wb_replay = super::snapshot_replay_envelopes(tasks, 42, &recent_quick_ids, false);
    let wb_ids: Vec<_> = wb_replay
        .iter()
        .filter_map(|env| match &env.event {
            hls_client::CoreEvent::TaskUpdated { snapshot } => Some(snapshot.task_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(wb_ids, vec!["task-active"]);
}

#[test]
fn failed_task_hud_retains_reason_handles_early_failure_and_dismisses_cleanly() {
    use super::{
        apply_hud_task_action_result, render_progress_hud, ActiveTaskHud, PresenterRuntimeSettings,
        ProgressWindow,
    };

    crate::offscreen::OffscreenPlatform::init_test();
    let mut hud = ActiveTaskHud::default();
    let t0 = std::time::Instant::now();

    // 1. Historical failed task never seen live must NOT pop up the HUD.
    let mut old_fail = hud_snapshot("old-fail", "failed");
    old_fail.error_message = Some("旧错误".into());
    assert!(hud.observe_at(old_fail, t0).is_none());

    // 2. Task that fails during early parsing (before entering downloading) MUST surface in HUD.
    assert!(hud
        .observe_at(hud_snapshot("early-fail", "parsing"), t0)
        .is_none());
    let mut early_failed = hud_snapshot("early-fail", "failed");
    early_failed.error_message = Some("HTTP 403 拒绝访问".into());
    let shown = hud
        .observe_at(early_failed.clone(), t0 + std::time::Duration::from_secs(1))
        .expect("early failure must appear in progress HUD");
    assert_eq!(shown.task_id, "early-fail");
    assert_eq!(shown.status, "failed");

    // 3. Render failed state and verify retry settles busy state cleanly.
    use slint::ComponentHandle;
    let progress = ProgressWindow::new().unwrap();
    let settings = PresenterRuntimeSettings {
        show_progress: true,
        open_folder_on_complete: true,
        ..Default::default()
    };
    assert!(settings.open_folder_on_complete);
    render_progress_hud(
        &progress.as_weak(),
        settings,
        &shown,
        (1, 1),
        "",
        None,
        None,
    );
    assert!(progress.get_failed());
    assert_eq!(progress.get_headline().as_str(), "下载失败");
    assert_eq!(progress.get_status_line().as_str(), "HTTP 403 拒绝访问");

    let rendered = std::sync::Mutex::new(Some("early-fail".to_string()));
    let gen = std::sync::atomic::AtomicU64::new(1);
    let hud_mutex = std::sync::Mutex::new(ActiveTaskHud::default());
    progress.set_action_busy(true);
    progress.set_pending_action("retry".into());
    apply_hud_task_action_result(
        &progress,
        &hud_mutex,
        &rendered,
        &gen,
        1,
        "early-fail",
        "retry",
        Ok(()),
    );
    assert!(!progress.get_action_busy());
    assert_eq!(progress.get_action_text().as_str(), "");

    // 4. Dismissing a failed entry while another active download exists switches to the active download.
    hud.observe_at(
        hud_snapshot("active-dl", "downloading"),
        t0 + std::time::Duration::from_secs(2),
    );
    let remaining = hud
        .dismiss_current_failed()
        .expect("dismissing failed alert must switch to remaining active task");
    assert_eq!(remaining.task_id, "active-dl");
    assert_eq!(remaining.status, "downloading");
}

#[test]
fn failed_task_without_filename_shows_title_in_progress_hud() {
    use super::{render_progress_hud, task_display_name, PresenterRuntimeSettings, ProgressWindow};
    use slint::ComponentHandle;

    crate::offscreen::OffscreenPlatform::init_test();

    let failed = TaskSnapshot {
        task_id: "task-1".into(),
        title: "retry-test.bin".into(),
        status: "failed".into(),
        ..Default::default()
    };
    assert_eq!(task_display_name(&failed), "retry-test.bin");
    assert_eq!(
        task_display_name(&TaskSnapshot {
            filename: "saved.bin".into(),
            ..failed.clone()
        }),
        "saved.bin"
    );
    assert_eq!(
        task_display_name(&TaskSnapshot {
            title: String::new(),
            ..failed.clone()
        }),
        "task-1"
    );

    let progress = ProgressWindow::new().unwrap();
    render_progress_hud(
        &progress.as_weak(),
        PresenterRuntimeSettings {
            show_progress: true,
            ..Default::default()
        },
        &failed,
        (1, 1),
        "",
        None,
        None,
    );
    assert!(progress.get_failed());
    assert_eq!(progress.get_filename().as_str(), "retry-test.bin");
}
