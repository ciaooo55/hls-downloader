//! Rebuild runtime state from committed rows after a panic under the Core lock.

use super::*;

impl PersistentCore {
    pub(super) fn load_runtime(store: &CoreStore) -> Result<CoreRuntime, String> {
        let snapshots = store.load_tasks()?;
        let specs = store.load_task_specs()?;
        let sequence = store.latest_sequence()?;
        let mut runtime = CoreRuntime::from_state(snapshots, specs, sequence);
        for encoded in store.query_handoffs(None, None, true)? {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&encoded) {
                if let Ok(request) =
                    serde_json::from_value::<crate::MediaPushRequest>(value.clone())
                {
                    if request.status == "pending" && !request.id.trim().is_empty() {
                        runtime.restore_pending_media_push(request);
                    }
                    continue;
                }
                if value.get("status").and_then(serde_json::Value::as_str) != Some("pending") {
                    continue;
                }
                if let Some(offer_value) = value.get("offer") {
                    if let Ok(offer) =
                        serde_json::from_value::<crate::ResourceOffer>(offer_value.clone())
                    {
                        runtime.restore_pending_handoff(offer);
                    }
                }
            }
        }
        Ok(runtime)
    }

    pub(crate) fn recover_runtime(&mut self) -> Result<(), String> {
        // Finish older off-lock writes before taking a consistent durable snapshot.
        // Never flush the possibly half-mutated runtime back into SQLite.
        self.wait_progress_writer_idle();
        // A failed reload must not let Drop persist untrusted progress later.
        self.volatile_tasks.clear();
        let runtime = Self::load_runtime(&self.store)?;
        let sequence = runtime.latest_sequence();
        self.runtime = runtime;
        self.reserved_sequence = sequence;
        self.persisted_progress.clear();
        self.store
            .settings_version()
            .fetch_add(1, Ordering::Release);
        // Keep the existing channels: subscribers and pending UI requests still
        // own these Arcs. The reserved sequence makes stale event cursors resync.
        let mut notified = self
            .event_notify
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *notified = sequence;
        self.event_notify.1.notify_all();
        Ok(())
    }
}
