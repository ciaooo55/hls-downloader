//! Fixtures.

use crate::*;

/// Render the real production popup components without Core IPC so automated
/// visual tests can inspect the first visible frame.  This closes the gap left
/// by `--self-test`, which intentionally checks only component construction.
#[cfg_attr(not(feature = "visual-fixtures"), allow(dead_code))]
pub(crate) fn run_visual_fixture(kind: &str, dark: bool) -> Result<(), Box<dyn std::error::Error>> {
    let quit_timer = Timer::default();
    let fixture_seconds = env::var("HLS_V7_PRESENTER_FIXTURE_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(20)
        .clamp(1, 600);
    quit_timer.start(
        TimerMode::SingleShot,
        Duration::from_secs(fixture_seconds),
        || {
            let _ = slint::quit_event_loop();
        },
    );

    match kind {
        "cast" => {
            let window = CastWindow::new()?;
            crate::native_window::apply_dialog_theme(&window, dark);
            window.global::<Tokens>().set_reduce_motion(true);
            window.show()?;
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "browser-install" => {
            let window = SystemWindow::new()?;
            crate::native_window::apply_dialog_theme(&window, dark);
            window.global::<Tokens>().set_reduce_motion(true);
            window.set_browser_status("浏览器扩展未连接".into());
            window.show()?;
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "settings" | "settings-appearance" | "settings-long-path" => {
            let window = SettingsWindow::new()?;
            crate::native_window::apply_dialog_theme(&window, dark);
            window.global::<Tokens>().set_reduce_motion(true);
            window.set_groups(slint::ModelRc::new(slint::VecModel::from(
                settings_editor::SettingsGroup::ALL
                    .iter()
                    .map(|group| group.label().into())
                    .collect::<Vec<_>>(),
            )));
            let appearance = kind == "settings-appearance";
            window.set_selected_group(
                if appearance {
                    settings_editor::SettingsGroup::General
                } else {
                    settings_editor::SettingsGroup::Download
                }
                .label()
                .into(),
            );
            let fields = if appearance {
                vec![
                    SettingField {
                        key: "theme_mode".into(),
                        label: "主题".into(),
                        kind: "choice".into(),
                        value: "跟随系统".into(),
                        choices: slint::ModelRc::new(slint::VecModel::from(vec![
                            "跟随系统".into(),
                            "浅色".into(),
                            "深色".into(),
                        ])),
                        choice_index: 0,
                        section: "外观".into(),
                        ..Default::default()
                    },
                    SettingField {
                        key: "reduce_motion".into(),
                        label: "减少动态效果".into(),
                        hint: "关闭窗口和列表的过渡动画".into(),
                        kind: "bool".into(),
                        section: "外观".into(),
                        ..Default::default()
                    },
                ]
            } else {
                vec![
                    SettingField {
                        key: "download_dir".into(),
                        label: "默认保存位置".into(),
                        value: if kind == "settings-long-path" {
                            r"D:\课程资料\2026\视频素材与课件\下载归档\Media-Downloads-December\已完成"
                        } else {
                            r"D:\下载"
                        }.into(),
                        kind: "directory".into(),
                        section: "保存位置".into(),
                        ..Default::default()
                    },
                    SettingField {
                        key: "auto_category".into(),
                        label: "按类型分开保存".into(),
                        hint: "媒体、程序、压缩包和其他文件分别存到下面的文件夹".into(),
                        checked: true,
                        kind: "bool".into(),
                        section: "保存位置".into(),
                        ..Default::default()
                    },
                    SettingField {
                        key: "speed_limit_enabled".into(),
                        label: "限制下载速度".into(),
                        hint: "主窗口状态栏也可以一键开关".into(),
                        kind: "bool".into(),
                        section: "速度".into(),
                        ..Default::default()
                    },
                    SettingField {
                        key: "speed_limit_kib".into(),
                        label: "速度上限".into(),
                        hint: "单位 KiB/s，作用于全部任务".into(),
                        value: "1024".into(),
                        kind: "number".into(),
                        section: "速度".into(),
                        ..Default::default()
                    },
                ]
            };
            window.set_fields(slint::ModelRc::new(slint::VecModel::from(fields)));
            window.set_status("修改后点击保存设置。".into());
            window.set_status_tone("info".into());
            window.show()?;
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "player" | "player-options" => {
            let window = PlayerWindow::new()?;
            crate::native_window::apply_dialog_theme(&window, dark);
            window.global::<Tokens>().set_reduce_motion(true);
            window.set_state(MediaView {
                title: "示例视频 · 1080p.mp4".into(),
                speed: 1.,
                position: 83.,
                duration: 360.,
                time: "01:23 / 06:00".into(),
                volume: 75.,
                audio: slint::ModelRc::new(slint::VecModel::from(vec![
                    "中文 · 立体声".into(),
                    "English · Stereo".into(),
                ])),
                subtitles: slint::ModelRc::new(slint::VecModel::from(vec![
                    "关闭字幕".into(),
                    "简体中文".into(),
                ])),
                ..Default::default()
            });
            window.set_options_open(kind == "player-options");
            window.show()?;
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "editor" | "editor-batch" => {
            let window = TaskEditorWindow::new()?;
            crate::native_window::apply_dialog_theme(&window, dark);
            window.global::<Tokens>().set_reduce_motion(true);
            window.set_download_dir(r"D:\Downloads\课程资料".into());
            if kind == "editor-batch" {
                window.set_mode("batch".into());
                window.set_url("https://media.example.test/lesson-01.mp4\nhttps://media.example.test/lesson-02.mp4".into());
                window.set_batch_preview("共 2 个地址".into());
                window.set_batch_preview_active(true);
            }
            window.show()?;
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "workbench" | "workbench-empty" | "workbench-states" | "transfer-details"
        | "transfer-inspector" => {
            let examples = [
                ("旅行纪录片 · 山间的早晨.mp4", "downloading", 64, 1520),
                ("摄影课程配套素材.zip", "downloading", 32, 860),
                ("年度报告.pdf", "completed", 100, 12),
                ("剪辑工具安装包.exe", "paused", 48, 256),
                ("海岸线 · 第三集.mp4", "queued", 0, 780),
                ("配乐与音效库.zip", "failed", 25, 184),
                ("城市夜景 · 延时摄影.mp4", "completed", 100, 625),
            ];
            let tasks = match kind {
                "workbench-empty" => Vec::new(),
                "transfer-details" | "transfer-inspector" => vec![progress_sample()],
                "workbench-states" => examples
                    .into_iter()
                    .enumerate()
                    .map(|(index, (name, status, percent, mib))| {
                        let total = mib * 1024 * 1024;
                        let action = match status {
                            "paused" => "resume",
                            "queued" => "start",
                            "failed" => "retry",
                            "completed" => "open",
                            _ => "pause",
                        };
                        TaskSnapshot {
                            task_id: format!("fixture-{index:04}"),
                            filename: name.into(),
                            url: format!("https://cdn.example.test/{name}"),
                            status: status.into(),
                            queue_index: index as i64,
                            total_bytes: Some(total),
                            downloaded_bytes: total * percent / 100,
                            speed_bytes_per_sec: if status == "downloading" {
                                total / 160
                            } else {
                                0
                            },
                            available_actions: vec![action.into()],
                            ..Default::default()
                        }
                    })
                    .collect(),
                _ => (0..1000)
                    .map(|index| TaskSnapshot {
                        task_id: format!("fixture-{index:04}"),
                        filename: if index < 2 {
                            format!("旅行纪录片 · 山间的早晨 · 中文字幕 {index:04}.mp4")
                        } else {
                            format!("示例视频 {index:04}.mp4")
                        },
                        status: if index % 3 == 0 {
                            "completed"
                        } else {
                            "downloading"
                        }
                        .into(),
                        queue_index: index,
                        downloaded_bytes: if index % 3 == 0 {
                            128 * 1024 * 1024
                        } else {
                            32 * 1024 * 1024
                        },
                        total_bytes: Some(128 * 1024 * 1024),
                        speed_bytes_per_sec: if index % 3 == 0 { 0 } else { 1024 * 1024 },
                        available_actions: if index % 3 == 0 {
                            vec!["open".into(), "open_folder".into(), "delete".into()]
                        } else {
                            vec!["pause".into(), "cancel".into()]
                        },
                        ..Default::default()
                    })
                    .collect(),
            };
            let workbench = workbench::Workbench::new(
                tasks,
                1,
                true,
                dark,
                env::var_os("HLS_V7_RENDER_MOTION").is_none(),
            )?;
            offscreen::OffscreenPlatform::sync_workbench_viewport(&workbench.window);
            workbench.show()?;
            if matches!(kind, "transfer-details" | "transfer-inspector") {
                workbench
                    .window
                    .set_inspector_open(kind == "transfer-inspector");
                workbench
                    .window
                    .invoke_select_row("fixture-progress-1".into(), false, false);
                if kind == "transfer-details" {
                    workbench.window.invoke_action("details".into());
                }
            }
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "confirm" | "confirm-plain" | "confirm-error" | "confirm-long" | "confirm-details"
        | "confirm-busy" => {
            let window = ConfirmWindow::new()?;
            window.on_move_window({
                let weak = window.as_weak();
                move |dx, dy| {
                    if let Some(item) = weak.upgrade() {
                        move_window(item.window(), dx, dy);
                    }
                }
            });
            window.set_window_title(CONFIRM.into());
            crate::native_window::apply_theme(&window, dark);
            window
                .global::<Tokens>()
                .set_reduce_motion(env::var_os("HLS_V7_RENDER_MOTION").is_none());
            window.set_filename("示例视频 · 1080p.mp4".into());
            window.set_download_dir(r"D:\下载\媒体".into());
            window.set_url("media.example.test/library/example-video.mp4".into());
            window.set_source_url("video.example.test/watch/42".into());
            window.set_source_host("video.example.test".into());
            window.set_resource_meta("HTTP · .mp4 · 128.0 MB".into());
            window.set_request_context("已安全继承网页凭据".into());
            window.set_request_details("请求方式：GET · 内容类型：video/mp4".into());
            window.set_category("media".into());
            window.set_queue_names(slint::ModelRc::new(slint::VecModel::from(vec![
                "默认队列".into(),
                "夜间队列".into(),
            ])));
            window.set_queue_index(0);
            window.set_recent_dirs(slint::ModelRc::new(slint::VecModel::from(vec![
                RecentFolder {
                    path: r"D:\下载\媒体".into(),
                    label: "媒体".into(),
                },
                RecentFolder {
                    path: r"D:\下载".into(),
                    label: "下载".into(),
                },
            ])));
            window.set_duplicate_text("已有同一地址的任务：示例视频.mp4（已暂停）".into());
            window.set_remaining("后面还有 2 个".into());
            window.set_free_space_hint("磁盘可用 186.4 GB".into());
            window.set_free_space_low(false);
            sync_confirm_save_preview(&window);
            if kind == "confirm-plain" {
                window.set_duplicate_text("".into());
                window.set_remaining("".into());
                window.set_queue_names(slint::ModelRc::new(slint::VecModel::from(vec![
                    "默认队列".into(),
                ])));
            }
            if kind == "confirm-error" {
                let (text, actions) = target_check::TargetIssue::NoPermission.presentation();
                set_confirm_issue(&window, &text, actions);
            }
            if kind == "confirm-long" {
                let directory = r"D:\下载\媒体\课程资料\2026 秋季学期\第十二周 · 网络与分布式系统\课堂录像与讲义（含字幕与补充材料）\2026-11-18 课堂实录与课后答疑汇总\已整理归档\分布式系统课程（2026 秋）完整录像、讲义、作业与参考资料备份——请勿删除或移动此文件夹，否则同步脚本会失败（第二版修订稿）";
                let filename = "分布式一致性协议实战：从 Paxos 到 Raft 的工程化落地与故障演练全程录像（高清 1080p · 含中英双语字幕、课后答疑、助教板书整理、往年期末真题讲解与实验环境搭建步骤的完整合集，第一部分至第三部分，另附全部课堂讨论记录与小组项目展示录像）.mp4";
                window.set_download_dir(directory.into());
                window.set_filename(filename.into());
                sync_confirm_save_preview(&window);
                window.set_duplicate_text("".into());
                let units = target_check::path_units(directory, filename);
                debug_assert!(units > 259);
                let (text, actions) = target_check::TargetIssue::TooLong { units }.presentation();
                set_confirm_issue(&window, &text, actions);
            }
            if kind == "confirm-busy" {
                // 点击「开始下载」后、主程序回执前的状态。
                window.set_duplicate_text("".into());
                window.set_busy(true);
            }
            if kind == "confirm-details" {
                window.set_details_expanded(true);
                window.set_duplicate_text("".into());
            }
            sync_recent_dir_index(&window, &window.get_download_dir());
            window.on_command({
                let weak = window.as_weak();
                move |command| {
                    if command == "more" {
                        if let Some(item) = weak.upgrade() {
                            toggle_confirm_details(&item);
                        }
                        return;
                    }
                    if command != "drag" {
                        let _ = slint::quit_event_loop();
                    }
                }
            });
            correct_native_click_position(window.window());
            window
                .window()
                .set_size(slint::LogicalSize::new(520.0, window.get_dialog_height()));
            window.show()?;
            round_native_window(window.window());
            fit_confirm_window(&window);
            // Standalone visual fixtures keep their taskbar identity so a
            // desktop reviewer can select the real production component.
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "progress" | "progress-expanded" | "progress-failed" => {
            let window = ProgressWindow::new()?;
            window.on_move_window({
                let weak = window.as_weak();
                move |dx, dy| {
                    if let Some(item) = weak.upgrade() {
                        move_window(item.window(), dx, dy);
                    }
                }
            });
            crate::native_window::apply_theme(&window, dark);
            window
                .global::<Tokens>()
                .set_reduce_motion(env::var_os("HLS_V7_RENDER_MOTION").is_none());
            populate_progress_fixture(&window, kind == "progress-expanded");
            if kind == "progress-failed" {
                render_progress_hud(
                    &window.as_weak(),
                    PresenterRuntimeSettings {
                        show_progress: true,
                        workbench_visible: true,
                        ..Default::default()
                    },
                    &TaskSnapshot {
                        task_id: "fixture-progress-failed".into(),
                        filename: "旅行纪录片 · 山间的早晨 · 中文字幕.mp4".into(),
                        status: "failed".into(),
                        error_message: Some("HTTP 403：下载地址已失效，请刷新地址后重试".into()),
                        downloaded_bytes: 82 * 1024 * 1024,
                        total_bytes: Some(128 * 1024 * 1024),
                        ..Default::default()
                    },
                    (1, 1),
                    "",
                    None,
                    None,
                );
            }
            correct_native_click_position(window.window());
            window.on_command({
                let weak = window.as_weak();
                move |command| {
                    if command == "toggle_expand" {
                        if let Some(item) = weak.upgrade() {
                            let next = !item.get_expanded();
                            resize_progress_window(&item, next);
                        }
                        return;
                    }
                    if command == "prev_task" || command == "next_task" {
                        if let Some(item) = weak.upgrade() {
                            let count = item.get_task_count().max(1);
                            let current = item.get_task_index().clamp(1, count) - 1;
                            let delta = if command == "prev_task" { -1 } else { 1 };
                            let next = (current + delta).rem_euclid(count) + 1;
                            item.set_task_index(next);
                        }
                        return;
                    }
                    let _ = slint::quit_event_loop();
                }
            });
            window.show()?;
            if kind == "progress-expanded" {
                resize_progress_window(&window, true);
            } else {
                round_native_window(window.window());
            }
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        "complete" | "complete-plain" => {
            let window = CompleteWindow::new()?;
            window.on_move_window({
                let weak = window.as_weak();
                move |dx, dy| {
                    if let Some(item) = weak.upgrade() {
                        move_window(item.window(), dx, dy);
                    }
                }
            });
            window.set_window_title(COMPLETE.into());
            window.set_task_id("fixture-complete".into());
            crate::native_window::apply_theme(&window, dark);
            window
                .global::<Tokens>()
                .set_reduce_motion(env::var_os("HLS_V7_RENDER_MOTION").is_none());
            window.set_filename("示例视频 · 1080p.mp4".into());
            window.set_details(r"128.0 MB · D:\下载\媒体".into());
            window.set_kind("media".into());
            if kind == "complete" {
                window.set_power_hint("关机 将在 300 秒后执行".into());
                window.set_power_action_label("关机".into());
                window.set_power_seconds(300);
            }
            correct_native_click_position(window.window());
            window.on_command(|_| {
                let _ = slint::quit_event_loop();
            });
            window.set_entered(false);
            window.show()?;
            play_complete_entrance(&window);
            round_native_window(window.window());
            write_ready_marker();
            slint::run_event_loop_until_quit()?;
        }
        _ => return Err(format!("unknown visual fixture: {kind}").into()),
    }
    quit_timer.stop();
    Ok(())
}

fn progress_sample() -> TaskSnapshot {
    let mb = 1024 * 1024;
    TaskSnapshot {
        task_id: "fixture-progress-1".into(),
        url: "https://media.example.test/lesson.mp4".into(),
        available_actions: vec!["pause".into(), "open_folder".into()],
        filename: "示例视频 · 1080p.mp4".into(),
        status: "downloading".into(),
        downloaded_bytes: 82 * mb,
        total_bytes: Some(128 * mb),
        speed_bytes_per_sec: (18.6 * mb as f64) as u64,
        active_workers: 3,
        max_workers: 8,
        completed_ranges: 2,
        total_ranges: 6,
        download_dir: r"D:\下载\媒体".into(),
        speed_history: vec![
            6 * mb,
            9 * mb,
            12 * mb,
            15 * mb,
            14 * mb,
            17 * mb,
            20 * mb,
            22 * mb,
            19 * mb,
            16 * mb,
            18 * mb,
            21 * mb,
            23 * mb,
            20 * mb,
            18 * mb,
            17 * mb,
            19 * mb,
            21 * mb,
            18 * mb,
            19 * mb,
        ],
        connection_parts: vec![
            hls_client::ConnectionPart {
                start: 0,
                end: 24 * mb - 1,
                done: 24 * mb,
                state: "done".into(),
            },
            hls_client::ConnectionPart {
                start: 24 * mb,
                end: 48 * mb - 1,
                done: 18 * mb,
                state: "active".into(),
            },
            hls_client::ConnectionPart {
                start: 48 * mb,
                end: 72 * mb - 1,
                done: 24 * mb,
                state: "done".into(),
            },
            hls_client::ConnectionPart {
                start: 72 * mb,
                end: 96 * mb - 1,
                done: 11 * mb,
                state: "active".into(),
            },
            hls_client::ConnectionPart {
                start: 96 * mb,
                end: 112 * mb - 1,
                done: 5 * mb,
                state: "retrying".into(),
            },
            hls_client::ConnectionPart {
                start: 112 * mb,
                end: 128 * mb - 1,
                done: 0,
                state: "queued".into(),
            },
        ],
        ..Default::default()
    }
}

pub(crate) fn populate_progress_fixture(window: &ProgressWindow, expanded: bool) {
    let sample_task = progress_sample();
    window.set_headline(format_progress_headline(&sample_task, true).into());
    window.set_filename(sample_task.filename.clone().into());
    window.set_progress(task_progress(&sample_task));
    window.set_progress_known(true);
    window.set_paused(false);
    window.set_processing(false);
    window.set_segments(slint::ModelRc::new(slint::VecModel::from(
        build_segment_blocks(&sample_task),
    )));
    window.set_status_line(format_progress_status_line(&sample_task, None).into());
    let (speed_history, speed_stats) = build_progress_speed_data(&sample_task);
    window.set_speed_history(slint::ModelRc::new(slint::VecModel::from(speed_history)));
    window.set_speed_stats(speed_stats.into());
    window.set_connection_summary(format_hud_connection_summary(&sample_task).into());
    window.set_task_index(1);
    window.set_task_count(3);
    window.set_can_open_folder(true);
    window.set_expanded(expanded);
}
