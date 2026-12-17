//! Transport.

use super::*;

pub(super) fn connect_existing_core(timeout: Duration) -> Result<CoreIpcClient, String> {
    CoreIpcClient::connect_existing(timeout)
}

/// Start the packaged Core only for allowed operations after probing an
/// already-running Core fails. Non-explicit autostart operations (`ping`,
/// `offer_local_file`, `recover_offer`) re-check `user-shutdown.marker` inside
/// the launch mutex so a concurrent tray quit can never be raced.
pub(super) fn connect_or_start_core(explicit_autostart: bool) -> Result<CoreIpcClient, String> {
    connect_or_start_core_with(
        explicit_autostart,
        || connect_existing_core(Duration::from_millis(10)),
        hls_client::is_user_shutdown_active,
        |first_error| {
            let root =
                crate::install_root().ok_or_else(|| format!("Core unavailable: {first_error}"))?;
            if explicit_autostart {
                hls_client::clear_user_shutdown();
            }
            crate::spawn_core(&root)
                .map(|_| ())
                .map_err(|error| format!("Core unavailable: {first_error}; start failed: {error}"))
        },
        CoreIpcClient::connect,
    )
}

pub(super) fn connect_or_start_core_with<C>(
    explicit_autostart: bool,
    mut probe_existing: impl FnMut() -> Result<C, String>,
    mut is_user_shutdown: impl FnMut() -> bool,
    mut start_core: impl FnMut(&str) -> Result<(), String>,
    mut connect_ready: impl FnMut() -> Result<C, String>,
) -> Result<C, String> {
    // 未运行时尽快启动；首次启动协调持续到 IPC 就绪，启动后的完整重试仍保留。
    match probe_existing() {
        Ok(client) => Ok(client),
        Err(first_error) => {
            let _launch = hls_client::instance::lock_core_launch()?;
            // 等待启动锁时，另一个 Host 可能已经使 Core 就绪。
            if let Ok(client) = probe_existing() {
                return Ok(client);
            }
            // 非显式冷启动操作在进入启动锁临界区后必须重查托盘退出标记，防止并发托盘退出被竞态拉活。
            if !explicit_autostart && is_user_shutdown() {
                return Err(format!("Core unavailable (user_shutdown): {first_error}"));
            }
            start_core(&first_error)?;

            // On a first launch the Core may still be opening its database when
            // the browser host reconnects. The engine's single-instance lock
            // makes this retry safe when several browser processes start at once.
            let mut last_error = None;
            for _ in 0..3 {
                match connect_ready() {
                    Ok(client) => return Ok(client),
                    Err(error) => last_error = Some(error),
                }
                thread::sleep(Duration::from_millis(150));
            }

            Err(format!(
                "Core did not become ready: {}",
                last_error.unwrap_or_else(|| "no connection attempt was made".to_string())
            ))
        }
    }
}

pub(super) fn is_explicit_autostart_op(op: &str) -> bool {
    matches!(op, "activate" | "offer" | "download" | "media_push")
}

pub(super) fn is_explicit_autostart_message(message: &Value) -> bool {
    let op = message.get("op").and_then(Value::as_str).unwrap_or("");
    is_explicit_autostart_op(op)
        || (op == "offer_local_file"
            && message
                .get("explicit_user_action")
                .and_then(Value::as_bool)
                .unwrap_or(false))
}

pub(super) fn autostart_policy_for_op(op: &str, user_shutdown_active: bool) -> CoreConnectPolicy {
    // Explicit user-initiated launch/action operations may always cold-start
    // HLSDownloaderEngine (clearing any prior tray-quit marker on spawn).
    // `ping`, `offer_local_file`, and `recover_offer` may cold-start Core only
    // when the user has NOT explicitly quit the engine from the system tray
    // (`user-shutdown.marker` absent). All other passive/polling/background ops
    // connect only to an already-running Core.
    if is_explicit_autostart_op(op)
        || (!user_shutdown_active && matches!(op, "ping" | "offer_local_file" | "recover_offer"))
    {
        CoreConnectPolicy::AllowAutostart
    } else {
        CoreConnectPolicy::ExistingOnly
    }
}

pub(super) fn core_connect_policy_with(
    message: &Value,
    user_shutdown_active: bool,
) -> CoreConnectPolicy {
    if is_explicit_autostart_message(message) {
        return CoreConnectPolicy::AllowAutostart;
    }
    let op = message.get("op").and_then(Value::as_str).unwrap_or("");
    autostart_policy_for_op(op, user_shutdown_active)
}

pub(super) fn is_pipe_transport_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.starts_with("Core pipe ")
        || error.starts_with("Core TCP ")
        || error.starts_with("Core IPC ")
        || error.starts_with("Core stream ")
        || lower.contains("broken pipe")
        || lower.contains("pipe has been ended")
        || lower.contains("os error 109")
        || lower.contains("os error 232")
        || lower.contains("os error 233")
        || lower.contains("unexpected eof")
        || lower.contains("failed to fill whole buffer")
}

pub(super) fn precommit_transport_error(error: String) -> String {
    if is_pipe_transport_error(&error) {
        format!("precommit:{error}")
    } else {
        error
    }
}

pub(super) fn is_safe_to_retry_after_transport_error(message: &Value) -> bool {
    // Only strictly read-only / idempotent operations (and `activate`, which
    // only propagates a pipe transport error from its pre-spawn `Ping` probe)
    // may auto-retry after a transport drop. Multi-RPC mutating ops (`download`,
    // `media_push`, `accept_handoff`, `reject_handoff`, etc.) can fail on a
    // follow-up write after step 1 already committed, so they must fail closed
    // and drop the dead session instead of replaying.
    let op = message.get("op").and_then(Value::as_str).unwrap_or("");
    if op == "subtitle" {
        return matches!(
            message
                .get("request")
                .and_then(|request| request.get("action"))
                .and_then(Value::as_str),
            Some("configuration" | "poll")
        );
    }
    matches!(
        op,
        "ping"
            | "activate"
            | "version"
            | "status"
            | "list_tasks"
            | "handoff_status"
            | "list_handoffs"
            | "get_takeover_settings"
            | "media_push_status"
            | "workbench_status"
    )
}

pub(super) fn dispatch_session_message<S>(
    session: &mut Option<S>,
    message: &Value,
    open: impl FnMut(CoreConnectPolicy) -> Result<S, String>,
    dispatch: impl FnMut(&mut S, &Value) -> Result<Value, String>,
) -> Value {
    dispatch_session_message_with_state(
        session,
        message,
        hls_client::is_user_shutdown_active,
        open,
        dispatch,
    )
}

pub(super) fn dispatch_session_message_with_state<S>(
    session: &mut Option<S>,
    message: &Value,
    is_user_shutdown: impl FnMut() -> bool,
    open: impl FnMut(CoreConnectPolicy) -> Result<S, String>,
    dispatch: impl FnMut(&mut S, &Value) -> Result<Value, String>,
) -> Value {
    dispatch_session_message_inner(
        session,
        message,
        |msg, is_shutdown| core_connect_policy_with(msg, is_shutdown()),
        is_user_shutdown,
        open,
        dispatch,
    )
}

#[cfg(test)]
pub(super) fn dispatch_session_message_with_policy<S>(
    session: &mut Option<S>,
    message: &Value,
    policy_for: impl FnMut(&Value) -> CoreConnectPolicy,
    open: impl FnMut(CoreConnectPolicy) -> Result<S, String>,
    dispatch: impl FnMut(&mut S, &Value) -> Result<Value, String>,
) -> Value {
    // Infer whether `policy_for` is blocking `ping` due to user-shutdown so
    // existing policy-closure tests also observe `error_code: "user_shutdown"`.
    let probe_ping = json!({"op": "ping"});
    let policy_cell = std::cell::RefCell::new(policy_for);
    dispatch_session_message_inner(
        session,
        message,
        |msg, _| (policy_cell.borrow_mut())(msg),
        || (policy_cell.borrow_mut())(&probe_ping) == CoreConnectPolicy::ExistingOnly,
        open,
        dispatch,
    )
}

pub(super) fn dispatch_session_message_inner<S>(
    session: &mut Option<S>,
    message: &Value,
    mut policy_for: impl FnMut(&Value, &mut dyn FnMut() -> bool) -> CoreConnectPolicy,
    mut is_user_shutdown: impl FnMut() -> bool,
    mut open: impl FnMut(CoreConnectPolicy) -> Result<S, String>,
    mut dispatch: impl FnMut(&mut S, &Value) -> Result<Value, String>,
) -> Value {
    let report_user_shutdown = |is_shutdown: &mut dyn FnMut() -> bool| -> bool {
        !is_explicit_autostart_message(message) && is_shutdown()
    };
    for attempt in 0..2 {
        let active = match session.as_mut() {
            Some(active) => active,
            None => {
                // Evaluate policy right before reconnecting so a tray quit written
                // while an earlier in-flight request was hitting the closing pipe
                // still blocks autostart on retry.
                let policy = policy_for(message, &mut is_user_shutdown);
                match open(policy) {
                    Ok(connected) => session.insert(connected),
                    Err(error) => {
                        eprintln!("Core still unavailable: {error}");
                        let shutdown_flag = report_user_shutdown(&mut is_user_shutdown)
                            || error.contains("(user_shutdown)");
                        return core_unreachable_response_with(shutdown_flag);
                    }
                }
            }
        };
        match dispatch(active, message) {
            Ok(value) => {
                let transport_failed = value
                    .get("transport_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || value.get("code").and_then(Value::as_str) == Some("core_unreachable");
                if transport_failed {
                    *session = None;
                }
                return value;
            }
            Err(error)
                if error
                    .strip_prefix("precommit:")
                    .is_some_and(is_pipe_transport_error) =>
            {
                *session = None;
                if attempt == 0 {
                    continue;
                }
                return core_unreachable_response_with(report_user_shutdown(&mut is_user_shutdown));
            }
            Err(error) if is_pipe_transport_error(&error) => {
                *session = None;
                if attempt == 0 && is_safe_to_retry_after_transport_error(message) {
                    continue;
                }
                return core_unreachable_response_with(report_user_shutdown(&mut is_user_shutdown));
            }
            Err(error) => return json!({"ok": false, "error": error}),
        }
    }
    core_unreachable_response_with(report_user_shutdown(&mut is_user_shutdown))
}

pub(super) fn core_unreachable_response() -> Value {
    core_unreachable_response_with(hls_client::is_user_shutdown_active())
}

pub(super) fn core_unreachable_response_with(user_shutdown: bool) -> Value {
    let mut response = json!({
        "ok": false,
        "code": "core_unreachable",
        "stage": "core",
        "error": "下载引擎未启动或无响应，请重试；仍失败时从开始菜单启动 HLS Downloader",
    });
    if user_shutdown {
        response["error_code"] = json!("user_shutdown");
        response["user_shutdown"] = json!(true);
    } else {
        response["transport_error"] = json!(true);
    }
    response
}

pub(super) fn attach_request_id(response: Value, request_id: String) -> Value {
    if request_id.is_empty() {
        return response;
    }
    let mut object = response.as_object().cloned().unwrap_or_default();
    object.insert("__request_id".into(), Value::String(request_id));
    Value::Object(object)
}
