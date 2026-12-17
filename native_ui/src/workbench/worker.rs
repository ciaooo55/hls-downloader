//! Worker.

use super::*;

pub(super) fn execute_workbench_job<C>(
    client: &mut Option<C>,
    last_request: &mut std::time::Instant,
    now: std::time::Instant,
    job: WorkbenchJob,
    mut connect: impl FnMut() -> Result<C, String>,
    mut send: impl FnMut(&mut C, &CorePipeRequest) -> Result<CorePipeResponse, String>,
    mut snapshot: impl FnMut(&mut C) -> Result<(Vec<TaskSnapshot>, u64, bool), String>,
) -> CorePipeResponse {
    // Core closes idle command pipes after 120 s. Reconnect before sending,
    // rather than retrying a mutation after its receipt becomes uncertain.
    if now.saturating_duration_since(*last_request) >= std::time::Duration::from_secs(60) {
        *client = None;
    }
    let failure_id = match &job {
        WorkbenchJob::Snapshot(id) | WorkbenchJob::Batch(id, _) => Some(*id),
        WorkbenchJob::Request(request) => request.request_id(),
    };
    let mut transport_broken = false;
    let result = (|| {
        let client = match client.as_mut() {
            Some(existing) => existing,
            None => client.insert(connect().inspect_err(|_| {
                transport_broken = true;
            })?),
        };
        match job {
            WorkbenchJob::Request(request) => send(client, &request).inspect_err(|_| {
                transport_broken = true;
            }),
            WorkbenchJob::Snapshot(request_id) => snapshot(client)
                .map(
                    |(tasks, latest_sequence, browser_connected)| CorePipeResponse::Snapshot {
                        request_id,
                        tasks,
                        latest_sequence,
                        browser_connected,
                    },
                )
                .inspect_err(|_| {
                    transport_broken = true;
                }),
            WorkbenchJob::Batch(request_id, commands) => {
                let mut events = Vec::new();
                // 切换到批量/cURL 模式时前置的 RejectHandoff 属于清理旧交接，不计入用户提交项编号。
                let item_count = commands
                    .iter()
                    .filter(|command| !matches!(command, CoreCommand::RejectHandoff { .. }))
                    .count();
                let multiple = item_count > 1;
                let mut item_index = 0usize;
                for command in commands {
                    let is_cleanup_reject =
                        item_count > 0 && matches!(command, CoreCommand::RejectHandoff { .. });
                    if !is_cleanup_reject {
                        item_index += 1;
                    }
                    match send(
                        client,
                        &CorePipeRequest::Command {
                            request_id,
                            command,
                        },
                    ) {
                        Ok(CorePipeResponse::Events {
                            events: mut result, ..
                        }) => {
                            if is_cleanup_reject {
                                // 旧交接已由编辑器放弃；过滤其错误或 HandoffResolved，避免污染本次批次结果。
                                result.retain(|event| {
                                    !matches!(
                                        event.event,
                                        CoreEvent::Error { .. } | CoreEvent::HandoffResolved { .. }
                                    )
                                });
                            } else if multiple {
                                for event in &mut result {
                                    if let CoreEvent::DuplicateOffered { message, .. }
                                    | CoreEvent::Error { message, .. } = &mut event.event
                                    {
                                        *message = format!("第 {item_index} 项：{message}");
                                    }
                                }
                            }
                            events.extend(result);
                        }
                        Ok(CorePipeResponse::Error { message, .. }) => {
                            if is_cleanup_reject {
                                continue;
                            }
                            events.push(EventEnvelope {
                                sequence: 0,
                                event: CoreEvent::Error {
                                    code: "batch_item_failed".into(),
                                    message: if multiple {
                                        format!("第 {item_index} 项：{message}")
                                    } else {
                                        message
                                    },
                                },
                            });
                        }
                        Ok(_) => {
                            transport_broken = true;
                            let message = if multiple && !is_cleanup_reject {
                                format!("第 {item_index} 项响应不兼容，后续项目未提交")
                            } else {
                                "引擎响应不兼容，请重试".into()
                            };
                            if item_index <= 1 {
                                return Err(message);
                            }
                            events.push(EventEnvelope {
                                sequence: 0,
                                event: CoreEvent::Error {
                                    code: "ui_connection".into(),
                                    message,
                                },
                            });
                            break;
                        }
                        Err(error) => {
                            // Never replay the remaining batch after transport failure.
                            transport_broken = true;
                            let message = if multiple && !is_cleanup_reject {
                                format!("第 {item_index} 项未能确认接收，后续项目未提交：{error}")
                            } else {
                                format!("未能确认引擎是否已接收请求：{error}")
                            };
                            if item_index <= 1 {
                                return Err(message);
                            }
                            events.push(EventEnvelope {
                                sequence: 0,
                                event: CoreEvent::Error {
                                    code: "ui_connection".into(),
                                    message,
                                },
                            });
                            break;
                        }
                    }
                }
                Ok(CorePipeResponse::Events { request_id, events })
            }
        }
    })();
    // A lost reply must not repeat a mutation. Reset the dead pipe without
    // refreshing the idle timer so the next action reconnects immediately.
    if transport_broken || result.is_err() {
        *client = None;
    } else {
        *last_request = now;
    }
    result.unwrap_or_else(|message| CorePipeResponse::Error {
        request_id: failure_id,
        code: "ui_connection".into(),
        message,
    })
}
