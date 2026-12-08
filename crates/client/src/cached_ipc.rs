//! Reusable IPC connection for thumbnail and subtitle requests.

use crate::{CoreIpcClient, CorePipeRequest, CorePipeResponse};
use std::time::{Duration, Instant};

const IDLE_REFRESH_AGE: Duration = Duration::from_secs(90);

pub struct CachedCoreIpcClient<C = CoreIpcClient> {
    inner: Option<(C, Instant)>,
}

impl<C> Default for CachedCoreIpcClient<C> {
    fn default() -> Self {
        Self { inner: None }
    }
}

impl CachedCoreIpcClient {
    /// A stale connection may be reopened and retried for read operations only.
    /// A write can have reached Core even when its response was lost.
    pub fn request(&mut self, request: &CorePipeRequest) -> Result<CorePipeResponse, String> {
        self.request_with(
            Instant::now(),
            request,
            CoreIpcClient::connect,
            |client, request| client.request(request),
        )
    }
}

impl<C> CachedCoreIpcClient<C> {
    pub fn clear(&mut self) {
        self.inner = None;
    }

    pub fn is_connected(&self) -> bool {
        self.inner.is_some()
    }

    fn request_with(
        &mut self,
        now: Instant,
        request: &CorePipeRequest,
        mut connect: impl FnMut() -> Result<C, String>,
        mut send: impl FnMut(&mut C, &CorePipeRequest) -> Result<CorePipeResponse, String>,
    ) -> Result<CorePipeResponse, String> {
        if self.inner.as_ref().is_some_and(|(_, last_used)| {
            now.saturating_duration_since(*last_used) >= IDLE_REFRESH_AGE
        }) {
            self.clear();
        }
        let (mut client, cached) = match self.inner.take() {
            Some((client, _)) => (client, true),
            None => (connect()?, false),
        };
        let response = match send(&mut client, request) {
            Ok(response) => response,
            Err(_) if cached && retryable_read(request) => {
                client = connect()?;
                send(&mut client, request)?
            }
            Err(error) => return Err(error),
        };
        self.inner = Some((client, Instant::now().max(now)));
        Ok(response)
    }
}

fn retryable_read(request: &CorePipeRequest) -> bool {
    match request {
        CorePipeRequest::PlayerThumbnail { .. } => true,
        CorePipeRequest::Subtitle { request, .. } => {
            matches!(request["action"].as_str(), Some("configuration" | "poll"))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_lost_write_reply_never_replays_an_applied_subtitle_operation() {
        for action in ["start", "audio", "commit", "reset"] {
            let now = Instant::now();
            let mut client = CachedCoreIpcClient {
                inner: Some(((), now)),
            };
            let request = CorePipeRequest::Subtitle {
                request_id: 1,
                request: json!({"action": action}),
            };
            let mut applied = Vec::new();
            let result = client.request_with(
                now,
                &request,
                || Ok(()),
                |_, request| {
                    if let CorePipeRequest::Subtitle { request, .. } = request {
                        applied.push(request["action"].as_str().unwrap().to_owned());
                    }
                    Err("reply lost after Core applied the operation".into())
                },
            );
            assert!(result.is_err());
            assert_eq!(applied, [action]);
            assert!(!client.is_connected());
        }
    }
    #[test]
    fn cached_subtitle_client_refreshes_after_idle_and_retries_once_on_broken_cached_pipe() {
        let t0 = Instant::now();
        let req = CorePipeRequest::Subtitle {
            request_id: 1,
            request: json!({"action": "poll"}),
        };
        let ok_response = || CorePipeResponse::Subtitle {
            request_id: 1,
            result: json!({"ok": true}),
        };

        // 1. Transport error on a brand-new connection does NOT reconnect/retry.
        let mut client = CachedCoreIpcClient::<usize>::default();
        let mut connects = 0usize;
        let mut sends = Vec::new();
        let first_err = client.request_with(
            t0,
            &req,
            || {
                connects += 1;
                Ok(connects)
            },
            |conn, _| {
                sends.push(*conn);
                Err("initial pipe broken".into())
            },
        );
        assert!(first_err.is_err());
        assert_eq!(connects, 1);
        assert_eq!(sends, vec![1]);
        assert!(!client.is_connected());

        // 2. Establish cached connection, reuse within < 90s, then recover transparently via
        //    a single reconnect-and-retry when the cached pipe breaks.
        client
            .request_with(
                t0,
                &req,
                || {
                    connects += 1;
                    Ok(connects)
                },
                |conn, _| {
                    sends.push(*conn);
                    Ok(ok_response())
                },
            )
            .unwrap();
        assert_eq!(connects, 2);

        // Reuse at +45s (< 90s): no new connect.
        let t1 = t0 + Duration::from_secs(45);
        client
            .request_with(
                t1,
                &req,
                || unreachable!("must reuse cached client"),
                |conn, _| {
                    assert_eq!(*conn, 2);
                    Ok(ok_response())
                },
            )
            .unwrap();

        // Cached pipe breaks at +60s (< 90s): reconnects once to conn 3 and succeeds!
        let t2 = t0 + Duration::from_secs(60);
        let mut attempt_on_t2 = 0;
        let recovered = client
            .request_with(
                t2,
                &req,
                || {
                    connects += 1;
                    Ok(connects)
                },
                |conn, _| {
                    attempt_on_t2 += 1;
                    if *conn == 2 {
                        Err("Core pipe closed".into())
                    } else {
                        assert_eq!(*conn, 3);
                        Ok(ok_response())
                    }
                },
            )
            .unwrap();
        assert!(matches!(recovered, CorePipeResponse::Subtitle { .. }));
        assert_eq!(attempt_on_t2, 2);
        assert_eq!(connects, 3);

        // 3. Proactive idle refresh at >= 90s drops conn 3 before sending and opens conn 4 directly.
        let t3 = t2 + Duration::from_secs(90);
        let mut seen_after_idle = Vec::new();
        client
            .request_with(
                t3,
                &req,
                || {
                    connects += 1;
                    Ok(connects)
                },
                |conn, _| {
                    seen_after_idle.push(*conn);
                    Ok(ok_response())
                },
            )
            .unwrap();
        assert_eq!(connects, 4);
        assert_eq!(seen_after_idle, vec![4]);
    }
}
