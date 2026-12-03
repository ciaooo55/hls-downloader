use std::collections::BTreeSet;
use syn::{parse::Parser, visit::Visit, Expr, Lit, Pat};

#[derive(Default)]
struct Actions {
    exact: BTreeSet<String>,
    prefixes: BTreeSet<String>,
}

fn action_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Path(path) => path.path.is_ident("action") || path.path.is_ident("command"),
        Expr::MethodCall(call) if call.method == "as_str" => action_expr(&call.receiver),
        _ => false,
    }
}

fn literal(expr: &Expr) -> Option<String> {
    if let Expr::Lit(expr) = expr {
        if let Lit::Str(value) = &expr.lit {
            return Some(value.value());
        }
    }
    None
}

impl Actions {
    fn pattern(&mut self, pattern: &Pat) {
        match pattern {
            Pat::Lit(expr) => {
                if let Lit::Str(value) = &expr.lit {
                    self.exact.insert(value.value());
                }
            }
            Pat::Or(pattern) => {
                for case in &pattern.cases {
                    self.pattern(case);
                }
            }
            _ => {}
        }
    }

    fn handles(&self, action: &str) -> bool {
        self.exact.contains(action) || self.prefixes.iter().any(|p| action.starts_with(p))
    }

    fn extend(&mut self, other: Self) {
        self.exact.extend(other.exact);
        self.prefixes.extend(other.prefixes);
    }
}

impl<'ast> Visit<'ast> for Actions {
    fn visit_expr_match(&mut self, expr: &'ast syn::ExprMatch) {
        if action_expr(&expr.expr) {
            for arm in &expr.arms {
                self.pattern(&arm.pat);
                if let Some((_, guard)) = &arm.guard {
                    struct Prefixes<'a>(&'a mut BTreeSet<String>);
                    impl<'ast> Visit<'ast> for Prefixes<'_> {
                        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
                            if call.method == "starts_with" {
                                if let Some(value) = call.args.first().and_then(literal) {
                                    self.0.insert(value);
                                }
                            }
                            syn::visit::visit_expr_method_call(self, call);
                        }
                    }
                    Prefixes(&mut self.prefixes).visit_expr(guard);
                }
            }
        }
        syn::visit::visit_expr_match(self, expr);
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_)) && action_expr(&expr.left) {
            if let Some(value) = literal(&expr.right) {
                self.exact.insert(value);
            }
        }
        syn::visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_macro(&mut self, expr: &'ast syn::ExprMacro) {
        if expr.mac.path.is_ident("matches") {
            let parser = |input: syn::parse::ParseStream<'_>| {
                let value: Expr = input.parse()?;
                input.parse::<syn::Token![,]>()?;
                let pattern = Pat::parse_multi_with_leading_vert(input)?;
                Ok((value, pattern))
            };
            if let Ok((value, pattern)) = parser.parse2(expr.mac.tokens.clone()) {
                if action_expr(&value) {
                    self.pattern(&pattern);
                }
            }
        }
    }
}

fn dispatcher(source: &str, names: &[&str]) -> Actions {
    let file = syn::parse_file(source).unwrap();
    let mut actions = Actions::default();
    let mut found = BTreeSet::new();
    for item in &file.items {
        match item {
            syn::Item::Fn(function) if names.iter().any(|name| function.sig.ident == name) => {
                found.insert(function.sig.ident.to_string());
                actions.visit_block(&function.block);
            }
            syn::Item::Impl(item) => {
                for item in &item.items {
                    if let syn::ImplItem::Fn(function) = item {
                        if names.iter().any(|name| function.sig.ident == name) {
                            found.insert(function.sig.ident.to_string());
                            actions.visit_block(&function.block);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(found.len(), names.len(), "dispatcher renamed: {names:?}");
    actions
}

fn callback_dispatcher(source: &str, receiver: &str) -> Actions {
    struct Callback<'a> {
        receiver: &'a str,
        actions: Actions,
        found: usize,
    }
    impl<'ast> Visit<'ast> for Callback<'_> {
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "on_command"
                && matches!(&*call.receiver, Expr::Path(path) if path.path.is_ident(self.receiver))
            {
                self.found += 1;
                for argument in &call.args {
                    self.actions.visit_expr(argument);
                }
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }
    let mut visitor = Callback {
        receiver,
        actions: Actions::default(),
        found: 0,
    };
    visitor.visit_file(&syn::parse_file(source).unwrap());
    assert_eq!(
        visitor.found, 1,
        "missing or ambiguous {receiver}.on_command"
    );
    visitor.actions
}

fn method_callback_dispatcher(source: &str, method: &str, callback: &str) -> Actions {
    struct Callback<'a> {
        method: &'a str,
        callback: &'a str,
        actions: Actions,
        found: usize,
    }
    impl<'ast> Visit<'ast> for Callback<'_> {
        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            if function.sig.ident == self.method {
                self.visit_block(&function.block);
            }
        }
        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == self.callback {
                self.found += 1;
                for argument in &call.args {
                    self.actions.visit_expr(argument);
                }
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }
    let mut visitor = Callback {
        method,
        callback,
        actions: Actions::default(),
        found: 0,
    };
    for item in syn::parse_file(source).unwrap().items {
        if let syn::Item::Impl(implementation) = item {
            visitor.visit_item_impl(&implementation);
        }
    }
    assert_eq!(visitor.found, 1, "missing or ambiguous {method}/{callback}");
    visitor.actions
}

fn model_actions(source: &str, name: &str, tuple_index: Option<usize>) -> BTreeSet<String> {
    struct Model<'a> {
        name: &'a str,
        tuple_index: Option<usize>,
        values: BTreeSet<String>,
    }
    impl<'ast> Visit<'ast> for Model<'_> {
        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            if function.sig.ident == self.name {
                self.visit_block(&function.block);
            }
        }
        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            if function.sig.ident == self.name {
                self.visit_block(&function.block);
            }
        }
        fn visit_expr_array(&mut self, array: &'ast syn::ExprArray) {
            for element in &array.elems {
                let value = match (self.tuple_index, element) {
                    (Some(index), Expr::Tuple(tuple)) => {
                        tuple.elems.iter().nth(index).and_then(literal)
                    }
                    (None, value) => literal(value),
                    _ => None,
                };
                if let Some(value) = value {
                    self.values.insert(value);
                }
            }
        }
    }
    let mut visitor = Model {
        name,
        tuple_index,
        values: BTreeSet::new(),
    };
    visitor.visit_file(&syn::parse_file(source).unwrap());
    assert!(
        !visitor.values.is_empty(),
        "no model actions found in {name}"
    );
    visitor.values
}

fn component<'a>(source: &'a str, name: &str) -> &'a str {
    source
        .split("export component ")
        .find(|part| part.starts_with(name))
        .unwrap()
}

fn tokens(source: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = source.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if c == '/' && chars.peek().is_some_and(|(_, c)| *c == '/') {
            for (_, c) in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
        } else if c == '"' {
            let mut escaped = false;
            for (end, c) in chars.by_ref() {
                if c == '"' && !escaped {
                    tokens.push(source[start..=end].to_owned());
                    break;
                }
                escaped = c == '\\' && !escaped;
            }
        } else if c.is_alphanumeric() || c == '_' {
            let mut end = start + c.len_utf8();
            while chars
                .peek()
                .is_some_and(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '-')
            {
                let (index, c) = chars.next().unwrap();
                end = index + c.len_utf8();
            }
            tokens.push(source[start..end].to_owned());
        } else if !c.is_whitespace() {
            tokens.push(c.to_string());
        }
    }
    tokens
}

fn strings(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .filter_map(|token| syn::parse_str::<syn::LitStr>(token).ok().map(|s| s.value()))
        .collect()
}

fn emitted(source: &str) -> BTreeSet<String> {
    let tokens = tokens(source);
    let mut result = BTreeSet::new();
    for index in 0..tokens.len().saturating_sub(1) {
        if matches!(tokens[index].as_str(), "action" | "command") && tokens[index + 1] == "(" {
            let mut depth = 1;
            let start = index + 2;
            let mut end = start;
            while depth != 0 {
                match tokens[end].as_str() {
                    "(" => depth += 1,
                    ")" => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            let arguments = &tokens[start..end - 1];
            let values = if arguments.get(1).is_some_and(|s| s == "+") {
                strings(&arguments[..1])
            } else {
                strings(arguments)
            };
            result.extend(values.into_iter().filter(|value| !value.is_empty()));
        }
        if tokens[index] == "for" && tokens.get(index + 3).is_some_and(|s| s == "[") {
            let start = index + 4;
            let end = start + tokens[start..].iter().position(|s| s == "]").unwrap();
            let variable = &tokens[index + 1];
            let body = &tokens[end..];
            if body
                .windows(3)
                .any(|w| w[0] == "action" && w[1] == "(" && &w[2] == variable)
            {
                result.extend(strings(&tokens[start..end]));
            }
        }
    }
    result
}

fn check(label: &str, slint: &str, actions: &Actions) {
    let emitted = emitted(slint);
    assert!(!emitted.is_empty(), "no actions extracted from {label}");
    let missing: Vec<_> = emitted
        .iter()
        .filter(|action| !actions.handles(action))
        .collect();
    assert!(
        missing.is_empty(),
        "{label}: unhandled UI actions: {missing:?}"
    );
}

#[test]
fn slint_actions_reach_rust_dispatchers() {
    let workbench = include_str!("workbench.rs");
    let main = include_str!("hot_main.rs");
    let hot = include_str!("../ui/hot.slint");
    let settings = method_callback_dispatcher(workbench, "open_settings", "on_action");
    assert!(!settings.handles("credentials"));
    let mut rules = dispatcher(include_str!("settings_editor.rs"), &["rule_action"]);
    rules.extend(method_callback_dispatcher(
        workbench,
        "open_settings",
        "on_site_rule_action",
    ));
    let mut queues = dispatcher(include_str!("queue_editor.rs"), &["edit"]);
    queues.extend(dispatcher(workbench, &["open_queues"]));
    let mut media = dispatcher(include_str!("media_controller.rs"), &["action"]);
    media.extend(dispatcher(
        include_str!("../../native_shell/src/download_worker.rs"),
        &["player_control"],
    ));
    for (label, source, actions) in [
        (
            "workbench",
            include_str!("../ui/workbench.slint"),
            dispatcher(workbench, &["action"]),
        ),
        ("settings", include_str!("../ui/settings.slint"), settings),
        ("site rules", include_str!("../ui/site_rules.slint"), rules),
        (
            "editor",
            include_str!("../ui/task_editor.slint"),
            dispatcher(workbench, &["editor_action"]),
        ),
        (
            "details",
            include_str!("../ui/details.slint"),
            dispatcher(workbench, &["open_details"]),
        ),
        ("queues", include_str!("../ui/queues.slint"), queues),
        (
            "resources",
            include_str!("../ui/resource_tools.slint"),
            dispatcher(include_str!("resource_tools.rs"), &["action"]),
        ),
        (
            "system",
            include_str!("../ui/system.slint"),
            dispatcher(include_str!("system_tools.rs"), &["action"]),
        ),
        (
            "services",
            include_str!("../ui/service_settings.slint"),
            dispatcher(include_str!("service_settings.rs"), &["action"]),
        ),
        (
            "cast",
            include_str!("../ui/cast_tools.slint"),
            dispatcher(include_str!("cast_tools.rs"), &["action"]),
        ),
        ("media", include_str!("../ui/media.slint"), media),
    ] {
        check(label, source, &actions);
    }
    for (name, receiver) in [
        ("ConfirmWindow", "confirm"),
        ("ProgressWindow", "progress"),
        ("CompleteWindow", "complete"),
    ] {
        check(
            name,
            component(hot, name),
            &callback_dispatcher(main, receiver),
        );
    }
    let actions = dispatcher(workbench, &["action"]);
    for (name, index) in [("render_toolbar", 0), ("render_menu", 1)] {
        for action in model_actions(workbench, name, Some(index)) {
            assert!(
                actions.handles(&action),
                "{name}: unhandled model action {action}"
            );
        }
    }
    let controls = model_actions(
        include_str!("../../native_shell/src/cast.rs"),
        "supported_actions",
        None,
    );
    for action in emitted(include_str!("../ui/cast_tools.slint")) {
        if let Some(control) = action.strip_prefix("control:") {
            assert!(
                controls.contains(control),
                "Core cannot handle cast action {action}"
            );
        }
    }
}

#[test]
fn every_slint_action_surface_is_audited() {
    let audited = [
        "workbench",
        "settings",
        "site_rules",
        "task_editor",
        "details",
        "queues",
        "resource_tools",
        "system",
        "service_settings",
        "cast_tools",
        "media",
        "hot",
    ];
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "slint")
            && !emitted(&std::fs::read_to_string(&path).unwrap()).is_empty()
        {
            assert!(
                audited.contains(&path.file_stem().unwrap().to_str().unwrap()),
                "add {} to the dispatcher audit",
                path.display()
            );
        }
    }
}

#[test]
fn scanner_rejects_unknown_actions_and_ignores_comments_and_forwarders() {
    assert!(
        emitted("// root.action(\"typo\");\naction(value) => { root.action(value); }").is_empty()
    );
    let actions = dispatcher("fn action(action: &str) { match action { \"save\" | \"close\" => (), value if value.starts_with(\"task:\") => (), _ => () } }", &["action"]);
    assert!(actions.handles("save"));
    assert!(actions.handles("task:pause"));
    assert!(!actions.handles("typo"));
    assert!(!actions.handles(""));
    assert_eq!(
        emitted("root.action(ok ? \"save\" : \"close\"); root.action(\"task:\" + item);"),
        BTreeSet::from(["save".into(), "close".into(), "task:".into()])
    );
}

#[test]
fn independent_preview_does_not_resize_the_player() {
    use slint::ComponentHandle;
    crate::offscreen::OffscreenPlatform::init_test();
    let player = crate::PlayerWindow::new().unwrap();
    player.show().unwrap();
    let height = player.get_video_height();
    let preview = crate::MediaPreviewWindow::new().unwrap();
    preview.set_thumbnail(slint::Image::from_rgb8(slint::SharedPixelBuffer::new(
        120, 68,
    )));
    preview.show().unwrap();
    slint::platform::update_timers_and_animations();
    assert_eq!(player.get_video_height(), height);
    preview.hide().unwrap();
    player.hide().unwrap();
}

#[test]
fn settings_switches_are_keyboard_accessible_and_disabled_while_saving() {
    use slint::{
        platform::{Key, WindowEvent},
        ComponentHandle, ModelRc, VecModel,
    };
    use std::{cell::RefCell, rc::Rc};

    crate::offscreen::OffscreenPlatform::init_test();
    let window = crate::SettingsWindow::new().unwrap();
    window.global::<crate::Tokens>().set_reduce_motion(true);
    window.set_groups(ModelRc::new(VecModel::from(vec!["通用".into()])));
    window.set_fields(ModelRc::new(VecModel::from(vec![crate::SettingField {
        key: "clipboard_watch".into(),
        label: "监视剪贴板".into(),
        kind: "bool".into(),
        section: "常规行为".into(),
        ..Default::default()
    }])));
    let edits = Rc::new(RefCell::new(Vec::new()));
    window.on_edited({
        let edits = edits.clone();
        move |key, value| {
            edits
                .borrow_mut()
                .push((key.to_string(), value.to_string()))
        }
    });
    window.show().unwrap();
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(880., 700.),
    });
    slint::platform::update_timers_and_animations();
    let press = |text: slint::SharedString| {
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    for _ in 0..12 {
        press(Key::Tab.into());
        press(" ".into());
        if !edits.borrow().is_empty() {
            break;
        }
    }
    assert_eq!(*edits.borrow(), [("clipboard_watch".into(), "true".into())]);
    press(" ".into());
    assert_eq!(edits.borrow().last().unwrap().1, "false");
    window.set_busy(true);
    press(" ".into());
    assert_eq!(edits.borrow().len(), 2);
    window.hide().unwrap();
}

#[test]
fn player_shortcuts_route_playback_and_clamp_volume() {
    use slint::{
        platform::{Key, WindowEvent},
        ComponentHandle,
    };
    use std::{cell::RefCell, rc::Rc};

    crate::offscreen::OffscreenPlatform::init_test();
    let player = crate::PlayerWindow::new().unwrap();
    player.set_state(crate::MediaView {
        volume: 98.,
        paused: true,
        ..Default::default()
    });
    let actions = Rc::new(RefCell::new(Vec::new()));
    let volumes = Rc::new(RefCell::new(Vec::new()));
    player.on_action({
        let actions = actions.clone();
        move |value| actions.borrow_mut().push(value.to_string())
    });
    player.on_volume({
        let volumes = volumes.clone();
        move |value| volumes.borrow_mut().push(value)
    });
    player.show().unwrap();
    for key in [
        "f".into(),
        "M".into(),
        Key::LeftArrow.into(),
        Key::RightArrow.into(),
        " ".into(),
        Key::UpArrow.into(),
        Key::Escape.into(),
    ] {
        player
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: key });
    }
    player.set_state(crate::MediaView {
        volume: 2.,
        ..Default::default()
    });
    player.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    assert_eq!(
        *actions.borrow(),
        [
            "fullscreen",
            "mute",
            "seek_back",
            "seek_fwd",
            "resume",
            "escape"
        ]
    );
    assert_eq!(*volumes.borrow(), [100., 0.]);
    player.hide().unwrap();
}

#[test]
fn workbench_task_shortcuts_stay_available_with_an_independent_player() {
    use crate::WorkbenchWindow;
    use slint::{
        platform::{Key, WindowEvent},
        ComponentHandle, SharedString,
    };
    use std::{cell::RefCell, rc::Rc};

    crate::offscreen::OffscreenPlatform::init_test();
    let ui = WorkbenchWindow::new().unwrap();
    let actions = Rc::new(RefCell::new(Vec::new()));
    let keys = Rc::new(RefCell::new(Vec::new()));
    ui.on_action({
        let actions = actions.clone();
        move |action| actions.borrow_mut().push(action.to_string())
    });
    ui.on_key_command({
        let keys = keys.clone();
        move |key, _, _| keys.borrow_mut().push(key.to_string())
    });
    ui.show().unwrap();
    let press = |text: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    let task_shortcuts = || {
        for key in [Key::Delete, Key::Return, Key::UpArrow, Key::DownArrow] {
            press(key.into());
        }
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        for key in ["a", "n", "v", "c"] {
            press(key.into());
        }
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
    };
    let player = crate::PlayerWindow::new().unwrap();
    player.set_fullscreen(true);
    player.show().unwrap();
    task_shortcuts();
    assert_eq!(
        *actions.borrow(),
        ["delete", "details", "new", "paste", "task:copy_file"]
    );
    assert_eq!(*keys.borrow(), ["up", "down", "select_all"]);
    press(Key::Escape.into());
    assert_eq!(
        keys.borrow().last().map(String::as_str),
        Some("clear_selection")
    );
    // New productivity shortcuts: Ctrl+, opens settings, Alt+I toggles inline inspector,
    // Space emits toggle_pause when at least one row is selected.
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    press(",".into());
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    assert_eq!(
        actions.borrow().last().map(String::as_str),
        Some("settings")
    );
    assert!(!ui.get_inspector_open());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Alt.into(),
    });
    press("i".into());
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Alt.into(),
    });
    assert!(ui.get_inspector_open());
    ui.set_selected_count(1);
    press(" ".into());
    assert_eq!(
        keys.borrow().last().map(String::as_str),
        Some("toggle_pause")
    );
    player.hide().unwrap();
    ui.hide().unwrap();
}

#[test]
fn search_focus_blocks_task_shortcuts_and_escape_exits_search() {
    use crate::WorkbenchWindow;
    use slint::{
        platform::{Key, WindowEvent},
        ComponentHandle, SharedString,
    };
    use std::{cell::RefCell, rc::Rc};

    crate::offscreen::OffscreenPlatform::init_test();
    let ui = WorkbenchWindow::new().unwrap();
    let actions = Rc::new(RefCell::new(Vec::new()));
    let keys = Rc::new(RefCell::new(Vec::new()));
    let query_edits = Rc::new(RefCell::new(Vec::new()));
    ui.on_action({
        let actions = actions.clone();
        move |action| actions.borrow_mut().push(action.to_string())
    });
    ui.on_key_command({
        let keys = keys.clone();
        move |key, _, _| keys.borrow_mut().push(key.to_string())
    });
    ui.on_query_edited({
        let query_edits = query_edits.clone();
        move |query| query_edits.borrow_mut().push(query.to_string())
    });
    ui.set_selected_count(1);
    ui.show().unwrap();
    let press = |text: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    // Focus search box via Ctrl+F.
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    press("f".into());
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    ui.set_query("demo".into());

    // While search has focus, task shortcuts must not fire.
    for key in [
        SharedString::from(" "),
        Key::Return.into(),
        Key::Delete.into(),
        Key::UpArrow.into(),
        Key::DownArrow.into(),
    ] {
        press(key);
    }
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    for key in ["a", "c", "v"] {
        press(key.into());
    }
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    assert!(
        actions.borrow().is_empty(),
        "search focus leaked task actions: {:?}",
        actions.borrow()
    );
    assert!(
        keys.borrow().is_empty(),
        "search focus leaked key commands: {:?}",
        keys.borrow()
    );

    // Escape clears query, emits query-edited(""), and returns focus to keyboard.
    press(Key::Escape.into());
    assert_eq!(ui.get_query().as_str(), "");
    assert_eq!(query_edits.borrow().last().map(String::as_str), Some(""));
    assert!(keys.borrow().is_empty());

    // Now focus is back on keyboard: task shortcuts work again.
    press(Key::DownArrow.into());
    press(" ".into());
    assert_eq!(*keys.borrow(), ["down", "toggle_pause"]);
    ui.hide().unwrap();
}

#[test]
fn task_editor_advanced_panel_can_collapse_even_with_values() {
    use crate::TaskEditorWindow;
    use slint::{
        platform::{Key, PointerEventButton, WindowEvent},
        ComponentHandle,
    };

    crate::offscreen::OffscreenPlatform::init_test();
    let editor = TaskEditorWindow::new().unwrap();
    assert!(!editor.get_has_advanced_values());
    assert!(!editor.get_advanced_expanded());

    editor.set_proxy("http://127.0.0.1:7890".into());
    assert!(editor.get_has_advanced_values());
    // Setting an advanced field must not lock advanced-expanded open.
    assert!(!editor.get_advanced_expanded());
    editor.set_advanced_expanded(true);
    assert!(editor.get_advanced_expanded());
    // Clearing all advanced fields must not snap the panel shut.
    editor.set_proxy("".into());
    assert!(!editor.get_has_advanced_values());
    assert!(editor.get_advanced_expanded());
    editor.set_advanced_expanded(false);
    assert!(!editor.get_advanced_expanded());

    editor.global::<crate::Tokens>().set_reduce_motion(true);
    editor.show().unwrap();
    editor
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    editor.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(720., 1000.),
    });
    slint::platform::update_timers_and_animations();
    let press = |text: slint::SharedString| {
        editor
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        editor
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    // Focus the audio field immediately before the disclosure, without activating
    // unrelated buttons or inserting spaces while searching for a tab stop.
    let position = slint::LogicalPosition::new(250., 237.);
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
        editor.window().dispatch_event(event);
    }
    press(Key::Tab.into());
    press(" ".into());
    assert!(
        editor.get_advanced_expanded(),
        "Tab and Space must open advanced options"
    );
    press(Key::Return.into());
    assert!(
        !editor.get_advanced_expanded(),
        "Enter must collapse the focused disclosure"
    );
    press(Key::Return.into());
    assert!(editor.get_advanced_expanded());
    std::thread::sleep(std::time::Duration::from_millis(5));
    slint::platform::update_timers_and_animations();
    press(Key::Tab.into());
    press(Key::DownArrow.into());
    assert_eq!(
        editor.get_method().as_str(),
        "POST",
        "Tab must enter the expanded fields"
    );
    // Collapsing while a field owns focus must block hidden edits immediately,
    // using the default animation duration, before processing another frame.
    editor.global::<crate::Tokens>().set_reduce_motion(false);
    editor.set_advanced_expanded(false);
    press(Key::DownArrow.into());
    assert_eq!(editor.get_method().as_str(), "POST");
    press(Key::Tab.into());
    press(" ".into());
    assert!(
        editor.get_start_paused(),
        "collapsed fields must be skipped by Tab"
    );
    editor.hide().unwrap();
}

#[test]
fn hot_combo_box_one_way_index_bindings_keep_changed_sync() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    for entry in std::fs::read_dir(&ui_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("slint") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let mut cursor = 0usize;
        while let Some(found) = source[cursor..].find("HotComboBox {") {
            let start = cursor + found;
            let mut depth = 0usize;
            let mut end = start;
            for (offset, ch) in source[start..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = start + offset + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let block = &source[start..end];
            if block.contains("current-index:") {
                assert!(
                    block.contains("changed "),
                    "{} has HotComboBox with one-way current-index: without changed sync:\n{block}",
                    path.display()
                );
            }
            cursor = end.max(start + 1);
        }
    }
}

mod form_interaction {
    use slint::{
        platform::{Key, WindowEvent},
        ComponentHandle,
    };

    fn prepare(window: &slint::Window, width: f32, height: f32) {
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        window.dispatch_event(WindowEvent::Resized {
            size: slint::LogicalSize::new(width, height),
        });
        slint::platform::update_timers_and_animations();
    }

    fn press(window: &slint::Window, text: slint::SharedString) {
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
    }

    #[test]
    fn confirm_queue_enter_does_not_submit_download() {
        use std::{cell::RefCell, rc::Rc};
        crate::offscreen::OffscreenPlatform::init_test();
        let window = crate::ConfirmWindow::new().unwrap();
        window.global::<crate::Tokens>().set_reduce_motion(true);
        window.set_filename("test.mp4".into());
        window.set_queue_names(slint::ModelRc::new(slint::VecModel::from(vec![
            "默认队列".into(),
            "视频队列".into(),
        ])));
        let commands = Rc::new(RefCell::new(Vec::new()));
        window.on_command({
            let commands = commands.clone();
            move |command| commands.borrow_mut().push(command.to_string())
        });
        window.show().unwrap();
        prepare(window.window(), 620., 680.);
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), Key::DownArrow.into());
            if window.get_queue_index() == 1 {
                break;
            }
        }
        assert_eq!(
            window.get_queue_index(),
            1,
            "Tab must reach the queue chooser"
        );
        press(window.window(), Key::Return.into());
        assert!(
            commands.borrow().is_empty(),
            "opening choices must not submit the offer: {:?}",
            commands.borrow()
        );
        press(window.window(), Key::Escape.into());
        assert!(
            commands.borrow().is_empty(),
            "closing choices must not reject the offer"
        );
        window.hide().unwrap();
    }

    #[test]
    fn settings_save_disables_secondary_entries() {
        use std::{cell::RefCell, rc::Rc};
        crate::offscreen::OffscreenPlatform::init_test();
        for (group, expected) in [
            ("网络", "default_cookie"),
            ("字幕翻译", "subtitle"),
            ("安全", "update"),
            ("浏览器", "extension"),
        ] {
            let window = crate::SettingsWindow::new().unwrap();
            window.global::<crate::Tokens>().set_reduce_motion(true);
            window.set_selected_group(group.into());
            let actions = Rc::new(RefCell::new(Vec::new()));
            window.on_action({
                let actions = actions.clone();
                move |action| actions.borrow_mut().push(action.to_string())
            });
            window.show().unwrap();
            prepare(window.window(), 880., 700.);
            for _ in 0..16 {
                press(window.window(), Key::Tab.into());
                press(window.window(), " ".into());
                if actions.borrow().iter().any(|action| action == expected) {
                    break;
                }
            }
            assert!(
                actions.borrow().iter().any(|action| action == expected),
                "{group} must expose its entry before saving"
            );
            actions.borrow_mut().clear();
            window.set_busy(true);
            press(window.window(), " ".into());
            assert!(
                actions.borrow().is_empty(),
                "focused {group} entry must stop activating during save"
            );
            for _ in 0..16 {
                press(window.window(), Key::Tab.into());
                press(window.window(), " ".into());
            }
            assert!(
                actions.borrow().iter().all(|action| action == "close"),
                "{group} entries must be disabled while saving: {:?}",
                actions.borrow()
            );
            window.hide().unwrap();
        }
    }

    #[test]
    fn queue_save_freezes_focused_fields_and_restores_editing() {
        crate::offscreen::OffscreenPlatform::init_test();
        let window = crate::QueueWindow::new().unwrap();
        window.global::<crate::Tokens>().set_reduce_motion(true);
        window.set_queue_name("队列".into());
        window.set_completion_action("无操作".into());
        window.show().unwrap();
        prepare(window.window(), 780., 1100.);
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), "x".into());
            if window.get_queue_name() != "队列" {
                break;
            }
        }
        let name = window.get_queue_name();
        assert_ne!(name, "队列", "Tab must reach queue name");
        window.set_busy(true);
        press(window.window(), "y".into());
        assert_eq!(
            window.get_queue_name(),
            name,
            "saving must freeze text input"
        );
        window.set_busy(false);
        press(window.window(), "z".into());
        assert_ne!(window.get_queue_name(), name);
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), " ".into());
            if window.get_queue_enabled() {
                break;
            }
        }
        assert!(window.get_queue_enabled(), "Tab must reach queue checkbox");
        window.set_busy(true);
        press(window.window(), " ".into());
        assert!(window.get_queue_enabled());
        window.set_busy(false);
        press(window.window(), " ".into());
        assert!(!window.get_queue_enabled());
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), Key::DownArrow.into());
            if window.get_completion_action() != "无操作" {
                break;
            }
        }
        let action = window.get_completion_action();
        assert_ne!(action, "无操作", "Tab must reach completion dropdown");
        window.set_busy(true);
        press(window.window(), Key::DownArrow.into());
        assert_eq!(window.get_completion_action(), action);
        window.hide().unwrap();
    }

    #[test]
    fn subtitle_read_and_save_freeze_preferences_until_ready() {
        crate::offscreen::OffscreenPlatform::init_test();
        let window = crate::ServiceSettingsWindow::new().unwrap();
        window.global::<crate::Tokens>().set_reduce_motion(true);
        window.set_mode("subtitle".into());
        window.set_loaded(true);
        window.show().unwrap();
        prepare(window.window(), 650., 1100.);
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), " ".into());
            if !window.get_show_source() {
                break;
            }
        }
        assert!(
            !window.get_show_source(),
            "Tab must reach subtitle preference checkbox"
        );
        window.set_busy(true);
        press(window.window(), " ".into());
        assert!(!window.get_show_source());
        window.set_busy(false);
        window.set_loaded(false);
        press(window.window(), " ".into());
        assert!(!window.get_show_source());
        window.set_loaded(true);
        press(window.window(), " ".into());
        assert!(window.get_show_source());
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), Key::DownArrow.into());
            if window.get_target() != "zh" {
                break;
            }
        }
        let target = window.get_target();
        assert_ne!(target, "zh", "Tab must reach target-language dropdown");
        window.set_busy(true);
        press(window.window(), Key::DownArrow.into());
        assert_eq!(window.get_target(), target);
        window.set_busy(false);
        window.set_loaded(false);
        press(window.window(), Key::DownArrow.into());
        assert_eq!(window.get_target(), target);
        window.set_loaded(true);
        press(window.window(), Key::DownArrow.into());
        assert_ne!(window.get_target(), target);
        window.hide().unwrap();
    }

    #[test]
    fn credential_save_freezes_host_and_recovers_after_response() {
        crate::offscreen::OffscreenPlatform::init_test();
        let window = crate::ServiceSettingsWindow::new().unwrap();
        window.set_mode("credentials".into());
        window.set_loaded(true);
        window.show().unwrap();
        prepare(window.window(), 650., 900.);
        for _ in 0..16 {
            press(window.window(), Key::Tab.into());
            press(window.window(), "x".into());
            if !window.get_host().is_empty() {
                break;
            }
        }
        let host = window.get_host();
        assert!(!host.is_empty(), "Tab must reach host input");
        window.set_busy(true);
        press(window.window(), "y".into());
        assert_eq!(window.get_host(), host);
        window.set_busy(false);
        press(window.window(), "z".into());
        assert_ne!(window.get_host(), host);
        window.hide().unwrap();
    }

    #[test]
    fn task_submission_and_probe_freeze_source_in_all_editor_modes() {
        crate::offscreen::OffscreenPlatform::init_test();
        for mode in ["new", "batch", "curl"] {
            let window = crate::TaskEditorWindow::new().unwrap();
            window.set_mode(mode.into());
            window.show().unwrap();
            prepare(window.window(), 720., 900.);
            for _ in 0..16 {
                press(window.window(), Key::Tab.into());
                press(window.window(), "x".into());
                if !window.get_url().is_empty() {
                    break;
                }
            }
            let url = window.get_url();
            assert!(!url.is_empty(), "Tab must reach {mode} source input");
            window.set_busy(true);
            press(window.window(), "y".into());
            assert_eq!(
                window.get_url(),
                url,
                "{mode} source must stay tied to submitted data"
            );
            window.set_busy(false);
            press(window.window(), "z".into());
            assert_ne!(window.get_url(), url);
            window.hide().unwrap();
        }
    }

    #[test]
    fn crawl_creation_freezes_focused_options() {
        crate::offscreen::OffscreenPlatform::init_test();
        let window = crate::ResourceToolsWindow::new().unwrap();
        window.set_mode("crawl".into());
        window.show().unwrap();
        prepare(window.window(), 880., 1000.);
        for _ in 0..24 {
            press(window.window(), Key::Tab.into());
            press(window.window(), " ".into());
            if !window.get_same_origin() {
                break;
            }
        }
        assert!(!window.get_same_origin(), "Tab must reach crawl options");
        window.set_busy(true);
        press(window.window(), " ".into());
        assert!(!window.get_same_origin());
        window.set_busy(false);
        press(window.window(), " ".into());
        assert!(window.get_same_origin());
        window.hide().unwrap();
    }
}

mod control_interaction {
    use slint::{
        platform::{Key, PointerEventButton, WindowEvent},
        ComponentHandle,
    };
    use std::{cell::RefCell, rc::Rc};

    slint::slint! {
        import { HotCloseButton, ChoiceButton, HotCheckBox, HotComboBox } from "../ui/theme.slint";
        import { WorkbenchButton } from "../ui/workbench_components.slint";
        export component ControlsWindow inherits Window {
            width: 300px; height: 280px;
            in property <bool> controls-enabled: true;
            in property <int> bound-index: 0;
            out property <int> current-index: combo.current-index;
            out property <string> current-value: combo.current-value;
            out property <bool> checked: checkbox.checked;
            callback fired(string);
            callback focus-combo();
            focus-combo => { combo.focus(); }
            FocusScope {
                width: parent.width; height: parent.height;
                key-pressed(event) => {
                    if event.text == " " || event.text == Key.Return { root.fired("parent"); return accept; }
                    return reject;
                }
                HotCloseButton { x: 20px; y: 20px; enabled: root.controls-enabled; clicked => { root.fired("close"); } }
                ChoiceButton { x: 20px; y: 70px; width: 200px; label: "选择设备"; enabled: root.controls-enabled; clicked => { root.fired("choice"); } }
                checkbox := HotCheckBox { x: 20px; y: 120px; text: "选择任务"; enabled: root.controls-enabled; toggled => { root.fired("check"); } }
                WorkbenchButton { x: 20px; y: 170px; width: 200px; icon: "pause"; label: "暂停"; enabled: root.controls-enabled; clicked => { root.fired("workbench"); } }
                combo := HotComboBox {
                    x: 20px; y: 220px; width: 200px; height: 34px;
                    model: ["默认队列", "视频队列", "归档队列"];
                    enabled: root.controls-enabled;
                    property <int> bound: root.bound-index;
                    current-index: root.bound-index;
                    changed bound => { self.current-index = root.bound-index; }
                    selected(value) => { root.fired(value); }
                }
            }
        }
    }

    fn press(window: &ControlsWindow, text: slint::SharedString) {
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }

    #[test]
    fn focused_controls_ignore_activation_after_becoming_disabled() {
        crate::offscreen::OffscreenPlatform::init_test();
        let window = ControlsWindow::new().unwrap();
        let fired = Rc::new(RefCell::new(Vec::new()));
        window.on_fired({
            let fired = fired.clone();
            move |value| fired.borrow_mut().push(value.to_string())
        });
        window.show().unwrap();
        window
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        slint::platform::update_timers_and_animations();
        for (name, y) in [
            ("close", 30.),
            ("choice", 80.),
            ("check", 130.),
            ("workbench", 180.),
        ] {
            window.set_controls_enabled(true);
            let position = slint::LogicalPosition::new(30., y);
            window.window().dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
            assert_eq!(fired.borrow().last().unwrap(), name);
            let before = fired.borrow().len();
            press(&window, " ".into());
            assert_eq!(fired.borrow().len(), before + 1, "{name} must accept Space");
            if name != "check" {
                press(&window, Key::Return.into());
                assert_eq!(fired.borrow().len(), before + 2, "{name} must accept Enter");
            }
            let before = fired.borrow().len();
            let checked = window.get_checked();
            window.set_controls_enabled(false);
            press(&window, " ".into());
            if name != "check" {
                press(&window, Key::Return.into());
            }
            assert_eq!(
                fired.borrow().len(),
                before,
                "disabled {name} must not activate or bubble to task shortcuts"
            );
            assert_eq!(window.get_checked(), checked);
        }
        window.hide().unwrap();
    }

    #[test]
    fn combo_selection_syncs_without_edits_and_stops_changing_when_disabled() {
        crate::offscreen::OffscreenPlatform::init_test();
        let window = ControlsWindow::new().unwrap();
        let fired = Rc::new(RefCell::new(Vec::new()));
        window.on_fired({
            let fired = fired.clone();
            move |value| fired.borrow_mut().push(value.to_string())
        });
        window.show().unwrap();
        window
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        window.set_bound_index(1);
        slint::platform::update_timers_and_animations();
        assert_eq!(window.get_current_index(), 1);
        assert_eq!(window.get_current_value().as_str(), "视频队列");
        assert!(
            fired.borrow().is_empty(),
            "loading a selection must not mark it edited"
        );
        window.invoke_focus_combo();
        press(&window, Key::DownArrow.into());
        assert_eq!(window.get_current_index(), 2);
        assert_eq!(*fired.borrow(), ["归档队列"]);
        window.set_bound_index(0);
        slint::platform::update_timers_and_animations();
        assert_eq!(window.get_current_index(), 0);
        assert_eq!(window.get_current_value().as_str(), "默认队列");
        assert_eq!(fired.borrow().len(), 1);
        window.set_controls_enabled(false);
        press(&window, Key::DownArrow.into());
        assert_eq!(window.get_current_index(), 0);
        assert_eq!(fired.borrow().len(), 1);
        window.hide().unwrap();
    }
}

#[test]
fn completion_action_choices_exclude_unsupported_exit_wire_value() {
    let allowed = ["", "none", "shutdown", "sleep", "hibernate"];
    let choices = crate::settings_editor::choice_options("completion_power_action");
    assert!(!choices.is_empty());
    for (wire, label) in choices {
        assert!(
            allowed.contains(wire),
            "unsupported completion_power_action option {wire} ({label})"
        );
        assert_ne!(*wire, "exit");
        assert_ne!(*label, "退出程序");
    }
    let queues = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/queues.slint"),
    )
    .unwrap();
    assert!(!queues.contains("退出程序"));
}
