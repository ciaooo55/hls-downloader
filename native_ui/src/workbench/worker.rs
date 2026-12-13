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
                let multiple = commands.len() > 1;
                for (index, command) in commands.into_iter().enumerate() {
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
                            if multiple {
                                for event in &mut result {
                                    if let CoreEvent::DuplicateOffered { message, .. }
                                    | CoreEvent::Error { message, .. } = &mut event.event
                                    {
                                        *message = format!("第 {} 项：{message}", index + 1);
                                    }
                                }
                            }
                            events.extend(result);
                        }
                        Ok(CorePipeResponse::Error { message, .. }) => {
                            events.push(EventEnvelope {
                                sequence: 0,
                                event: CoreEvent::Error {
                                    code: "batch_item_failed".into(),
                                    message: format!("第 {} 项：{message}", index + 1),
                                },
                            });
                        }
                        Ok(_) => {
                            transport_broken = true;
                            let message = format!("第 {} 项响应不兼容，后续项目未提交", index + 1);
                            if index == 0 {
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
                            let message =
                                format!("第 {} 项未能确认接收，后续项目未提交：{error}", index + 1);
                            if index == 0 {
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
