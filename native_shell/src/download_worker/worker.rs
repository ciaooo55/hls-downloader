//! Download worker execution, failure reporting and registration ownership.

use super::{
    failure_stage, is_auto_retryable_task_failure, run_task_with_progress,
    take_internal_teardown_control, task_failure_from_error, CoreCoordinator, TaskPaths,
};
use std::collections::HashSet;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

pub(super) const WORKER_PANIC_ERROR: &str = "download worker panicked";

pub(super) struct WorkerRegistration {
    task_id: String,
    active: Arc<Mutex<HashSet<String>>>,
    registered: bool,
}

impl WorkerRegistration {
    pub(super) fn for_registered(task_id: String, active: Arc<Mutex<HashSet<String>>>) -> Self {
        Self {
            task_id,
            active,
            registered: true,
        }
    }

    fn retire(&mut self) {
        if !self.registered {
            return;
        }
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Clear the old rate limit before another worker can claim this task ID.
        crate::net_policy::clear_scoped_limit(&format!("task:{}", self.task_id));
        active.remove(&self.task_id);
        crate::sleep_inhibit::set_active(!active.is_empty());
        self.registered = false;
    }
}

impl Drop for WorkerRegistration {
    fn drop(&mut self) {
        self.retire();
    }
}

impl CoreCoordinator {
    pub(super) fn run_worker(&self, task_id: String, mut registration: WorkerRegistration) {
        let result = catch_unwind(AssertUnwindSafe(|| {
            run_task_with_progress(Arc::clone(&self.core), &task_id)
        }))
        .unwrap_or_else(|_| Err(WORKER_PANIC_ERROR.into()));
        self.finish_worker(&task_id, &mut registration, result);
        registration.retire();
        let _ = self.start_next_queued(false);
    }

    pub(super) fn finish_worker(
        &self,
        task_id: &str,
        registration: &mut WorkerRegistration,
        result: Result<(), String>,
    ) {
        let core = &self.core;
        let retries = &self.retries;
        if let Err(error) = result {
            let control = self
                .lock()
                .ok()
                .and_then(|guard| guard.task_spec(task_id).cloned())
                .and_then(|spec| TaskPaths::for_task(task_id, &spec).ok())
                .map(|paths| {
                    let internal_teardown = take_internal_teardown_control(&paths.control);
                    let current = crate::http_engine::read_control(&paths.control);
                    if internal_teardown && matches!(current, crate::http_engine::Control::Cancel) {
                        crate::http_engine::Control::Run
                    } else {
                        current
                    }
                })
                .unwrap_or(crate::http_engine::Control::Run);
            let checkpoint_failed = error.starts_with("DASH 直播断点保存失败：");
            let status =
                if matches!(control, crate::http_engine::Control::Cancel) || error == "canceled" {
                    "canceled"
                } else if !checkpoint_failed
                    && (matches!(control, crate::http_engine::Control::Pause) || error == "paused")
                {
                    "paused"
                } else {
                    "failed"
                };
            let relay_core = Arc::clone(core);
            // 结束事件的文件事实同样在取锁前采集（任务登记已随 worker 返回而注销）。
            let _facts = crate::progress_facts::prepare_for(core, task_id);
            let settled = self.lock().map(|mut core| {
                // 先应用中继中排队的最后一次周期进度，结束状态基于最新字节数。
                crate::progress_relay::flush_task_locked(&relay_core, &mut core, task_id);
                let mut reported_failure: Option<(u32, String)> = None;
                if let Some(current) = core.snapshot(task_id).cloned() {
                    let terminal_or_ignored = matches!(
                        current.status.as_str(),
                        "canceled" | "cancelled" | "completed" | "done"
                    ) || (current.status == "paused"
                        && !checkpoint_failed
                        && status != "canceled");
                    if !terminal_or_ignored {
                        let downloaded = current.downloaded_bytes;
                        let total = current.total_bytes;
                        let stage = if status == "paused" {
                            "waiting".to_string()
                        } else if status == "failed" {
                            failure_stage(&current.stage, &error)
                        } else {
                            "finished".to_string()
                        };
                        if status == "failed" {
                            let attempt = {
                                let mut map =
                                    retries.lock().unwrap_or_else(|error| error.into_inner());
                                let slot = map.entry(task_id.to_string()).or_insert(0);
                                *slot = current.error_attempt.max(*slot).saturating_add(1);
                                *slot
                            };
                            let (url, has_credential_ref) = core
                                .task_spec(task_id)
                                .map(|spec| (spec.url.clone(), spec.credential_ref.is_some()))
                                .unwrap_or_default();
                            let failure = task_failure_from_error(
                                &error,
                                &stage,
                                &url,
                                attempt,
                                has_credential_ref,
                            );
                            let failure_code = failure.code.clone();
                            crate::record_runtime_log(
                                "task_failed",
                                serde_json::json!({
                                    "task_id": task_id, "stage": stage, "code": failure_code,
                                    "http_status": failure.http_status, "attempt": attempt,
                                    "downloaded_bytes": downloaded, "total_bytes": total,
                                }),
                            );
                            // 写库失败时运行态仍进入 failed，不会留下“下载中”却没有 worker 的任务。
                            if let Err(persist_error) = core.settle_failure(task_id, failure) {
                                log_unpersisted_final_state(task_id, "failed", &persist_error);
                            }
                            reported_failure = Some((attempt, failure_code));
                        } else if let Err(persist_error) =
                            core.settle_progress(task_id, downloaded, total, &stage, status)
                        {
                            log_unpersisted_final_state(task_id, status, &persist_error);
                        }
                        // 常驻 Core 的启动器可能已关闭诊断管道；日志写失败不能污染任务锁。
                        let _ = writeln!(std::io::stderr(), "v7 task {task_id} {status}: {error}");
                    }
                }
                // Remove the retiring worker under `core` lock (`core -> active` order)
                // BEFORE auto-retry transitions status back to `"queued"`.
                registration.retire();
                if let Some((attempt, failure_code)) = reported_failure {
                    let max = core
                        .store()
                        .setting_u64("auto_retry_failed_max", 0)
                        .unwrap_or(0);
                    // HTTP 引擎已经完成传输级重试。鉴权、失效地址、磁盘满、缺少 FFmpeg、
                    // DRM 保护、域名白名单与私网/代理策略等确定性错误不能在队列中自动死循环重排。
                    if u64::from(attempt) <= max
                        && max > 0
                        && !self.update_shutdown.load(Ordering::SeqCst)
                        && !self.is_task_deleting(task_id).unwrap_or(false)
                        && is_auto_retryable_task_failure(&failure_code, &error)
                    {
                        if let Some(snap) = core.snapshot(task_id).cloned() {
                            if !matches!(
                                snap.status.as_str(),
                                "paused" | "canceled" | "cancelled" | "completed" | "done"
                            ) {
                                if let Err(persist_error) = core.settle_progress(
                                    task_id,
                                    snap.downloaded_bytes,
                                    snap.total_bytes,
                                    "waiting",
                                    "queued",
                                ) {
                                    log_unpersisted_final_state(task_id, "queued", &persist_error);
                                }
                            }
                        }
                    }
                } else if status == "canceled" {
                    if let Ok(mut map) = retries.lock() {
                        map.remove(task_id);
                    }
                }
            });
            if let Err(lock_error) = settled {
                log_unpersisted_final_state(task_id, status, &lock_error);
            }
        } else if let Ok(mut map) = retries.lock() {
            map.remove(task_id);
        }
    }
}

fn log_unpersisted_final_state(task_id: &str, status: &str, error: &str) {
    crate::record_runtime_log(
        "task_final_state_unpersisted",
        serde_json::json!({"task_id": task_id, "status": status, "error": error}),
    );
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn registration_retires_on_unwind_without_removing_a_replacement() {
        let active = Arc::new(Mutex::new(HashSet::from(["task".into(), "other".into()])));
        let _other = WorkerRegistration::for_registered("other".into(), Arc::clone(&active));
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _registration =
                WorkerRegistration::for_registered("task".into(), Arc::clone(&active));
            panic!("worker unwind");
        }));
        assert!(result.is_err());
        assert_eq!(*active.lock().unwrap(), HashSet::from(["other".into()]));

        active.lock().unwrap().insert("task".into());
        let mut retiring = WorkerRegistration::for_registered("task".into(), Arc::clone(&active));
        retiring.retire();
        active.lock().unwrap().insert("task".into());
        let _replacement = WorkerRegistration::for_registered("task".into(), Arc::clone(&active));
        drop(retiring);
        assert!(active.lock().unwrap().contains("task"));
    }
}
