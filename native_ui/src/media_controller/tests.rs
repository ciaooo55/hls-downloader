use super::*;
use slint::Model;

fn track_event(sequence: u64, title: &str) -> EventEnvelope {
    serde_json::from_value(serde_json::json!({
        "sequence": sequence,
        "event": {"kind": "player_session", "active": true, "title": "test.mp4",
            "session_generation": 42, "status": "PLAYING", "duration_seconds": 120.0,
            "position_seconds": sequence as f64,
            "tracks": [
                {"id": "1", "kind": "audio", "title": title, "language": "en", "selected": true},
                {"id": "2", "kind": "audio", "title": "Chinese", "language": "zh", "selected": false},
                {"id": "3", "kind": "sub", "title": "Captions", "language": "en", "selected": false}
            ]}
    })).unwrap()
}

fn observed_controller() -> (Rc<MediaController>, Rc<RefCell<Vec<CorePipeRequest>>>) {
    let main = WorkbenchWindow::new().unwrap();
    let requests = Rc::new(RefCell::new(Vec::new()));
    let ids = Cell::new(0);
    let controller = MediaController::new(
        main,
        {
            let requests = requests.clone();
            Rc::new(move |request| {
                requests.borrow_mut().push(request);
                true
            })
        },
        Rc::new(move || {
            let id = ids.get() + 1;
            ids.set(id);
            id
        }),
    );
    (controller, requests)
}

#[test]
fn recovery_retries_initial_status_before_a_player_session_is_known() {
    crate::offscreen::OffscreenPlatform::init_test();
    let (controller, requests) = observed_controller();
    let initial_status = controller.pending_status.get().unwrap();
    controller.response(&CorePipeResponse::Error {
        request_id: Some(initial_status),
        code: "ui_connection".into(),
        message: "connection interrupted".into(),
    });
    assert!(!controller.active.get());
    controller
        .next_status
        .set(Instant::now() + Duration::from_secs(60));
    requests.borrow_mut().clear();
    controller.tick();
    assert!(requests.borrow().is_empty(), "wait before retrying status");
    controller.next_status.set(Instant::now());
    controller.tick();
    assert!(matches!(requests.borrow().as_slice(),
        [CorePipeRequest::Command { command: CoreCommand::PlayerControl { action }, .. }]
        if action == "status"));
    let status_id = controller.pending_status.get().unwrap();
    controller.response(&CorePipeResponse::Events {
        request_id: status_id,
        events: Vec::new(),
    });
    let mut inactive = track_event(1, "");
    if let CoreEvent::PlayerSession { active, .. } = &mut inactive.event {
        *active = false;
    }
    controller.event(&inactive);
    requests.borrow_mut().clear();
    controller.next_status.set(Instant::now());
    controller.tick();
    assert!(
        requests.borrow().is_empty(),
        "an idle player must not keep polling"
    );
}

#[test]
fn resync_waits_for_session_before_embedding_and_resuming_subtitles() {
    crate::offscreen::OffscreenPlatform::init_test();
    let (controller, requests) = observed_controller();
    let session = |sequence| {
        let mut event = track_event(sequence, "English");
        if let CoreEvent::PlayerSession {
            layout_generation,
            paused,
            ..
        } = &mut event.event
        {
            *layout_generation = 19;
            *paused = true;
        }
        event
    };
    controller.event(&session(1));
    controller
        .subtitles
        .borrow()
        .playback_command_sent(90, true);
    assert!(controller.subtitles.borrow().playback_response(90, true));
    controller
        .subtitles
        .borrow()
        .playback_command_sent(91, false);
    controller.resynchronize();
    requests.borrow_mut().clear();
    controller.tick();
    assert!(
        requests.borrow().is_empty(),
        "reconnection cannot establish the current player layout without a status response"
    );
    let status_id = controller.pending_status.get().unwrap();
    controller.response(&CorePipeResponse::Error {
        request_id: Some(status_id),
        code: "ui_connection".into(),
        message: "retry status".into(),
    });
    controller.next_status.set(Instant::now());
    controller.tick();
    assert!(requests.borrow().iter().all(|request| matches!(request,
        CorePipeRequest::Command { command: CoreCommand::PlayerControl { action }, .. } if action == "status")));
    assert!(
        !requests.borrow().is_empty(),
        "failed resync status must be retried"
    );
    controller.event(&session(2));
    requests.borrow_mut().clear();
    controller.tick();
    assert!(requests.borrow().iter().any(|request| matches!(request,
        CorePipeRequest::PlayerEmbed { embed, .. } if embed.layout_generation > 19)));
    assert!(requests.borrow().iter().any(|request| matches!(request,
        CorePipeRequest::PlayerControl { session_generation: 42, action, .. } if action == "resume")),
        "an automatic pause must remain recoverable after reconnect");
}

#[test]
fn failed_stop_refreshes_status_without_losing_subtitle_pause_ownership() {
    crate::offscreen::OffscreenPlatform::init_test();
    let (controller, requests) = observed_controller();
    let session = |sequence| {
        let mut event = track_event(sequence, "English");
        if let CoreEvent::PlayerSession { paused, .. } = &mut event.event {
            *paused = true;
        }
        event
    };
    controller.event(&session(1));
    let status_id = controller.pending_status.get().unwrap();
    controller.response(&CorePipeResponse::Events {
        request_id: status_id,
        events: Vec::new(),
    });
    controller
        .subtitles
        .borrow()
        .playback_command_sent(90, true);
    assert!(controller.subtitles.borrow().playback_response(90, true));
    controller
        .subtitles
        .borrow()
        .playback_command_sent(91, false);
    controller.action("stop");
    let stop_id = controller.pending_stop.get().unwrap();
    controller.event(&session(2));
    requests.borrow_mut().clear();
    controller.response(&CorePipeResponse::Error {
        request_id: Some(stop_id),
        code: "stop_failed".into(),
        message: "still playing".into(),
    });
    assert!(controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    assert!(requests.borrow().iter().any(|request| matches!(request,
        CorePipeRequest::Command { command: CoreCommand::PlayerControl { action }, .. } if action == "status")));
    requests.borrow_mut().clear();
    controller.tick();
    assert!(
        requests.borrow().is_empty(),
        "failed stop must wait for fresh playback state"
    );
    controller.event(&session(3));
    controller.tick();
    assert!(requests.borrow().iter().any(|request| matches!(request,
        CorePipeRequest::PlayerControl { action, .. } if action == "resume")));
}

#[test]
fn player_options_keep_playback_shortcuts() {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    crate::offscreen::OffscreenPlatform::init_test();
    for x in [642., 692.] {
        let player = PlayerWindow::new().unwrap();
        player.set_state(MediaView {
            duration: 120.,
            speed: 1.,
            ..Default::default()
        });
        let actions = Rc::new(RefCell::new(Vec::new()));
        player.on_action({
            let actions = actions.clone();
            move |action| actions.borrow_mut().push(action.to_string())
        });
        player.show().unwrap();
        player
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        player.window().dispatch_event(WindowEvent::Resized {
            size: slint::LogicalSize::new(760., 480.),
        });
        slint::platform::update_timers_and_animations();
        let position = slint::LogicalPosition::new(x, 438.);
        for event in [
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            },
        ] {
            player.window().dispatch_event(event);
        }
        assert!(player.get_options_open());
        for text in ["m".into(), "f".into(), " ".into(), Key::Escape.into()] {
            player
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        assert_eq!(
            *actions.borrow(),
            ["mute", "fullscreen", "pause", "escape"],
            "opening options must retain player keyboard focus"
        );
        player.hide().unwrap();
    }
}

#[test]
fn track_click_survives_status_poll() {
    use slint::platform::{PointerEventButton, WindowEvent};
    crate::offscreen::OffscreenPlatform::init_test();
    let main = WorkbenchWindow::new().unwrap();
    let ids = Rc::new(Cell::new(0));
    let controller = MediaController::new(
        main,
        Rc::new(|_| true),
        Rc::new(move || {
            let id = ids.get() + 1;
            ids.set(id);
            id
        }),
    );
    controller.event(&track_event(1, "English"));
    let player = controller.player.borrow().as_ref().unwrap().clone_strong();
    player.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(760., 480.),
    });
    player.set_options_open(true);
    let selected = Rc::new(RefCell::new(Vec::new()));
    player.on_audio({
        let selected = selected.clone();
        move |index| selected.borrow_mut().push(index)
    });
    slint::platform::update_timers_and_animations();
    let position = slint::LogicalPosition::new(200., 414.);
    player.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    controller.event(&track_event(2, "English"));
    slint::platform::update_timers_and_animations();
    player
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    assert_eq!(
        *selected.borrow(),
        [0],
        "unchanged tracks must not destroy a pressed choice"
    );
    controller.event(&track_event(3, "Updated audio"));
    assert!(player
        .get_state()
        .audio
        .row_data(0)
        .unwrap()
        .contains("Updated audio"));
    player.hide().unwrap();
}

#[test]
fn playback_opens_a_separate_window_and_closing_only_stops_the_player() {
    crate::offscreen::OffscreenPlatform::init_test();
    let main = WorkbenchWindow::new().unwrap();
    main.show().unwrap();
    let requests = Rc::new(RefCell::new(Vec::new()));
    let ids = Rc::new(Cell::new(0));
    let reject_stop = Rc::new(Cell::new(false));
    let controller = MediaController::new(
        main.clone_strong(),
        {
            let requests = requests.clone();
            let reject_stop = reject_stop.clone();
            Rc::new(move |request| {
                let sent = !(reject_stop.get()
                    && matches!(&request, CorePipeRequest::PlayerControl { action, .. } if action == "stop"));
                requests.borrow_mut().push(request);
                sent
            })
        },
        Rc::new(move || {
            let id = ids.get() + 1;
            ids.set(id);
            id
        }),
    );
    let event = |generation, sequence| {
        serde_json::from_value::<EventEnvelope>(serde_json::json!({
        "sequence": sequence,
        "event": {"kind": "player_session", "active": true, "title": "test.mp4", "session_generation": generation, "status": "PLAYING", "volume": 60.0}
    })).unwrap()
    };
    controller.event(&event(42, 1));
    assert!(controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    assert!(!controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    assert!(main.window().is_visible());
    assert!(
        matches!(requests.borrow().last(), Some(CorePipeRequest::PlayerControl { session_generation: 42, action, .. }) if action == "stop")
    );
    assert!(requests.borrow().iter().all(|request| matches!(
        request,
        CorePipeRequest::Command {
            command: CoreCommand::PlayerControl { .. },
            ..
        } | CorePipeRequest::PlayerControl { .. }
    )));
    // An in-flight status event cannot reopen a window the user just closed.
    let pending_stop = controller.pending_stop.get();
    controller.resynchronize();
    assert!(controller.closing.get());
    assert_eq!(controller.pending_stop.get(), pending_stop);
    controller.event(&event(42, 2));
    assert!(!controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    controller.event(&event(43, 3));
    assert!(controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    controller.resynchronize();
    assert!(controller.keeps_ui_alive());
    assert!(controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    controller.event(&event(43, 4));
    reject_stop.set(true);
    controller.action("stop");
    assert!(!controller.closing.get());
    assert!(controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    reject_stop.set(false);
    controller.action("stop");
    let request_id = controller.pending_stop.get().unwrap();
    controller.response(&CorePipeResponse::Error {
        request_id: Some(request_id),
        code: "stop_failed".into(),
        message: "Cannot stop playback".into(),
    });
    assert!(!controller.closing.get());
    assert!(controller
        .player
        .borrow()
        .as_ref()
        .unwrap()
        .window()
        .is_visible());
    controller.action("stop");
    main.hide().unwrap();
}

#[cfg(windows)]
#[test]
fn shrinking_the_fullscreen_video_exposes_parent_pixels() {
    let fullscreen = VideoHost {
        parent: Some(42),
        x: 0,
        y: 45,
        width: 1600,
        height: 1015,
    };
    let docked = VideoHost {
        parent: fullscreen.parent,
        x: 0,
        y: 502,
        width: 1400,
        height: 206,
    };
    assert!(fullscreen.exposes_parent_pixels(&docked));
    assert!(!docked.exposes_parent_pixels(&fullscreen));
    assert!(!docked.exposes_parent_pixels(&docked));
}
