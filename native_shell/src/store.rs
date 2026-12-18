//! SQLite persistence for the resident Rust Core.
//!
//! Only UI-safe task snapshots are stored here. Browser credentials and replay
//! material will live in the DPAPI-backed credential vault and are referenced
//! by opaque IDs rather than being copied into task rows or diagnostics.

use crate::{CoreEvent, EventEnvelope, TaskSnapshot, TaskSpec};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

mod schema;
pub use schema::CURRENT_SCHEMA_VERSION;
pub(crate) const DEFAULT_COOKIE_CREDENTIAL_REF: &str = "settings:default-cookie";
pub(crate) const SUBTITLE_API_KEY_CREDENTIAL_REF: &str = "subtitle:dashscope";

// Only seed a missing database. Publish a complete, flushed file without replacing a
// concurrent creator. Existing files (including version 0) always go through SQLite.
pub(crate) fn seed_server_database(path: &Path) -> std::io::Result<()> {
    if path.try_exists()? || path == Path::new(":memory:") {
        return Ok(());
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        if Path::new(&sidecar).try_exists()? {
            return Ok(());
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".init-{}", std::process::id()));
    crate::atomic_replace::write_staged(
        Path::new(&temporary),
        include_bytes!(concat!(env!("OUT_DIR"), "/first-run.db")),
        fs::OpenOptions::new().create_new(true),
    )?;
    let result = crate::atomic_replace::move_file_exclusive(Path::new(&temporary), path);
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub struct CoreStore {
    pub(crate) connection: Connection,
    path: Option<PathBuf>,
    settings_version: Arc<AtomicU64>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ExplicitProxy {
    proxy: String,
}

/// One half of an atomic credential write.  `Delete` removes the row.
#[derive(Debug, Clone, Copy)]
pub enum CredentialWrite<'a> {
    Store {
        credential_ref: &'a str,
        protected_blob: &'a str,
        kind: &'a str,
    },
    Delete {
        credential_ref: &'a str,
    },
}
impl CoreStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let started = std::time::Instant::now();
        let profile = std::env::var_os("HLS_V7_STARTUP_PROFILE").is_some();
        let mark = |stage: &str| {
            if profile {
                eprintln!(
                    "core_sqlite_open stage={stage} elapsed_us={}",
                    started.elapsed().as_micros()
                );
            }
        };
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create Core data directory: {error}"))?;
        }
        mark("directory_ready");
        let connection = Connection::open(path)
            .map_err(|error| format!("open Core database {}: {error}", path.display()))?;
        mark("connection_ready");
        let existing: u32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| format!("read Core database {}: {error}", path.display()))?;
        if !matches!(existing, 0 | CURRENT_SCHEMA_VERSION) {
            return Err(format!(
                "Core database {} has unsupported schema version {existing}, expected {CURRENT_SCHEMA_VERSION}",
                path.display()
            ));
        }
        mark("version_read");
        let mut store = Self {
            connection,
            path: Some(path.to_path_buf()),
            settings_version: Arc::new(AtomicU64::new(1)),
        };
        // 文件库可能另有进度写线程的连接（见 `progress_writer`）。显式事务一律 IMMEDIATE：
        // 先拿写锁（受 busy_timeout 等待），避免 WAL 下“先读后写”的延迟事务在另一连接提交后
        // 直接返回 SQLITE_BUSY_SNAPSHOT 而不重试。单连接时行为与 DEFERRED 等价。
        store
            .connection
            .set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        store.initialize(existing)?;
        store.collect_browser_exports();
        mark("initialized");
        Ok(store)
    }

    pub fn in_memory() -> Result<Self, String> {
        let connection = Connection::open_in_memory()
            .map_err(|error| format!("open in-memory Core database: {error}"))?;
        let mut store = Self {
            connection,
            path: None,
            settings_version: Arc::new(AtomicU64::new(1)),
        };
        store.initialize(0)?;
        Ok(store)
    }

    pub(crate) fn settings_version(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.settings_version)
    }

    fn bump_settings_version(&self) {
        self.settings_version.fetch_add(1, Ordering::Release);
    }

    fn commit_with_durability<T: serde::Serialize + serde::de::DeserializeOwned, R>(
        &mut self,
        durable: bool,
        value: T,
        operation: impl FnOnce(T, &Transaction<'_>) -> Result<R, String>,
    ) -> Result<R, String> {
        if !durable {
            return self.write_sanitized(value, operation);
        }
        let previous: i64 = self
            .connection
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .map_err(|error| format!("read Core durability: {error}"))?;
        if previous >= 2 {
            return self.write_sanitized(value, operation);
        }
        // SQLite forbids this switch inside a transaction. The owning Core lock
        // covers the switch, transaction and restoration.
        self.connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|error| format!("enable Core durable commit: {error}"))?;
        let result = self.write_sanitized(value, operation);
        if let Err(error) = self.connection.pragma_update(None, "synchronous", previous) {
            // A successful COMMIT must stay successful. Retaining FULL is safe;
            // reporting failure here would roll memory back behind durable data.
            crate::record_runtime_log(
                "database_sync_restore_failed",
                serde_json::json!({"error": error.to_string()}),
            );
        }
        result
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn schema_version(&self) -> Result<u32, String> {
        self.connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| format!("read Core schema version: {error}"))
    }

    pub(crate) fn output_identity(&self, id: &str) -> Result<Option<String>, String> {
        self.connection
            .prepare_cached("SELECT file_identity FROM task_outputs WHERE task_id=?1")
            .map_err(|e| e.to_string())?
            .query_row([id], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())
    }

    pub(crate) fn save_output_identity(&self, id: &str, identity: &str) -> Result<(), String> {
        self.connection
            .execute(
                "INSERT OR REPLACE INTO task_outputs(task_id,file_identity) VALUES(?1,?2)",
                params![id, identity],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn load_tasks(&self) -> Result<Vec<TaskSnapshot>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT snapshot_json FROM tasks ORDER BY created_at_ms, task_id")
            .map_err(|error| format!("prepare Core task restore: {error}"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| format!("query Core tasks: {error}"))?;
        let mut tasks = Vec::new();
        for row in rows {
            let json = row.map_err(|error| format!("read Core task row: {error}"))?;
            let snapshot = serde_json::from_str(&json)
                .map_err(|error| format!("decode Core task snapshot: {error}"))?;
            tasks.push(snapshot);
        }
        Ok(tasks)
    }

    pub fn load_task_specs(&self) -> Result<Vec<(String, TaskSpec)>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT task_id, spec_json FROM task_specs ORDER BY task_id")
            .map_err(|error| format!("prepare Core spec restore: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| format!("query Core task specs: {error}"))?;
        let mut specs = Vec::new();
        for row in rows {
            let (task_id, json) =
                row.map_err(|error| format!("read Core task spec row: {error}"))?;
            let spec = serde_json::from_str(&json)
                .map_err(|error| format!("decode Core task spec {task_id}: {error}"))?;
            specs.push((task_id, spec));
        }
        Ok(specs)
    }

    pub fn load_task_log(&self, task_id: &str, limit: usize) -> Result<Vec<String>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT message FROM logs WHERE task_id = ?1 ORDER BY id DESC LIMIT ?2")
            .map_err(|error| format!("prepare Core task log {task_id}: {error}"))?;
        let rows = statement
            .query_map(params![task_id, limit.clamp(1, 500) as i64], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| format!("query Core task log {task_id}: {error}"))?;
        let mut lines = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("read Core task log {task_id}: {error}"))?;
        lines.reverse();
        Ok(lines)
    }

    pub fn latest_sequence(&self) -> Result<u64, String> {
        self.connection
            .query_row(
                "SELECT sequence FROM event_checkpoints WHERE checkpoint_id = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map(|value| value.unwrap_or(0).max(0) as u64)
            .map_err(|error| format!("read Core event checkpoint: {error}"))
    }

    /// Raises the persisted event checkpoint to `sequence` without writing any
    /// event. Core uses it before handing out sequences for progress events
    /// that skip SQLite, so a restart resumes above every sequence already
    /// published. Never lowers the checkpoint.
    pub(crate) fn reserve_event_sequence(&mut self, sequence: u64) -> Result<(), String> {
        let value = i64::try_from(sequence)
            .map_err(|_| "Core event sequence exceeds SQLite INTEGER range".to_string())?;
        self.connection
            .execute(
                "INSERT INTO event_checkpoints(checkpoint_id, sequence) VALUES (1, ?1)\
                 ON CONFLICT(checkpoint_id) DO UPDATE SET sequence = MAX(sequence, excluded.sequence)",
                params![value],
            )
            .map(|_| ())
            .map_err(|error| format!("reserve Core event checkpoint: {error}"))
    }

    /// Opens a second connection to the same database for the off-lock
    /// progress writer. `None` for in-memory stores (no shared file).
    pub(crate) fn open_progress_writer_connection(&self) -> Option<Connection> {
        let path = self.path.as_ref()?;
        let mut connection = Connection::open(path).ok()?;
        connection
            .execute_batch(
                "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;",
            )
            .ok()?;
        connection.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        Some(connection)
    }

    /// Writes in-memory task snapshots that are newer than their rows (the
    /// progress Core kept off the hot path). The checkpoint is only raised.
    pub(crate) fn persist_task_snapshots(
        &mut self,
        snapshots: &[TaskSnapshot],
        sequence: u64,
    ) -> Result<(), String> {
        if snapshots.is_empty() {
            return Ok(());
        }
        let value = i64::try_from(sequence)
            .map_err(|_| "Core event sequence exceeds SQLite INTEGER range".to_string())?;
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| format!("begin Core progress flush: {error}"))?;
        for snapshot in snapshots {
            upsert_task(&transaction, snapshot, sequence)?;
        }
        transaction
            .execute(
                "INSERT INTO event_checkpoints(checkpoint_id, sequence) VALUES (1, ?1)\
                 ON CONFLICT(checkpoint_id) DO UPDATE SET sequence = MAX(sequence, excluded.sequence)",
                params![value],
            )
            .map_err(|error| format!("persist Core progress checkpoint: {error}"))?;
        transaction
            .commit()
            .map_err(|error| format!("commit Core progress flush: {error}"))
    }

    pub fn apply_events(&mut self, events: &[EventEnvelope]) -> Result<(), String> {
        self.apply_events_and_spec(events, None)
    }

    pub fn apply_events_and_spec(
        &mut self,
        events: &[EventEnvelope],
        spec: Option<&TaskSpec>,
    ) -> Result<(), String> {
        self.apply_events_spec_and_settings(events, spec, None, None, None)
    }

    pub fn apply_events_and_settings(
        &mut self,
        events: &[EventEnvelope],
        settings: &BTreeMap<String, serde_json::Value>,
    ) -> Result<(), String> {
        self.apply_events_spec_and_settings(events, None, Some(settings), None, None)
    }

    pub(crate) fn apply_events_and_handoff(
        &mut self,
        events: &[EventEnvelope],
        handoff: &crate::contract::BrowserHandoff,
    ) -> Result<(), String> {
        self.apply_events_spec_and_settings(events, None, None, Some(handoff), None)
    }

    pub(crate) fn apply_events_spec_and_handoff(
        &mut self,
        events: &[EventEnvelope],
        spec: Option<&TaskSpec>,
        handoff: Option<&crate::contract::BrowserHandoff>,
        explicit_proxy: Option<&str>,
    ) -> Result<(), String> {
        self.apply_events_spec_and_settings(events, spec, None, handoff, explicit_proxy)
    }

    fn apply_events_spec_and_settings(
        &mut self,
        events: &[EventEnvelope],
        spec: Option<&TaskSpec>,
        settings: Option<&BTreeMap<String, serde_json::Value>>,
        handoff: Option<&crate::contract::BrowserHandoff>,
        explicit_proxy: Option<&str>,
    ) -> Result<(), String> {
        if events.is_empty()
            && spec.is_none()
            && settings.is_none_or(BTreeMap::is_empty)
            && handoff.is_none()
        {
            return Ok(());
        }
        let needs_store_write = handoff.is_some()
            || spec.is_some()
            || settings.is_some_and(|map| !map.is_empty())
            || events
                .iter()
                .any(|envelope| event_requires_store_write(&envelope.event));
        if !needs_store_write {
            return Ok(());
        }
        let durable = handoff.is_some()
            || spec.is_some()
            || settings.is_some_and(|map| !map.is_empty())
            || events
                .iter()
                .any(|envelope| is_durable_event(&envelope.event));
        let wrote_settings = settings.is_some_and(|map| !map.is_empty());
        // Keep the proxy field visible to credential sanitization in this transaction.
        let explicit_proxy = explicit_proxy.map(|proxy| ExplicitProxy {
            proxy: proxy.trim().to_string(),
        });
        let values = (
            events.to_vec(),
            spec.cloned(),
            settings.cloned(),
            handoff.cloned(),
            explicit_proxy,
        );
        let result = self.commit_with_durability(durable, values, |(events, spec, settings, handoff, explicit_proxy), transaction| {
            let events = events.as_slice();
            let spec = spec.as_ref();
            let settings = settings.as_ref();
            let handoff = handoff.as_ref();
            if let Some(handoff) = handoff {
                let encoded = serde_json::to_string(handoff)
                    .map_err(|error| format!("encode Core handoff: {error}"))?;
                upsert_handoff_row(
                    transaction,
                    &handoff.id,
                    &encoded,
                    &handoff.status,
                    handoff.task_id.as_deref(),
                    handoff.created_at_ms,
                )?;
            }
            for envelope in events {
                match &envelope.event {
                    CoreEvent::TaskCreated { snapshot } | CoreEvent::TaskUpdated { snapshot } => {
                        upsert_task(transaction, snapshot, envelope.sequence)?;
                        if snapshot.status == "failed" {
                            if let Some(line) = snapshot.log_tail.last() {
                                append_task_log(transaction, snapshot, "error", line)?;
                            }
                        }
                    }
                    CoreEvent::TaskProgress { snapshot } => {
                        upsert_task(transaction, snapshot, envelope.sequence)?;
                        if let Some(line) = snapshot.log_tail.last() {
                            append_task_log(transaction, snapshot, "progress", line)?;
                        }
                    }
                    CoreEvent::TaskDeleted { task_id } => {
                        transaction
                            .execute("DELETE FROM tasks WHERE task_id = ?1", params![task_id])
                            .map_err(|error| format!("delete Core task {task_id}: {error}"))?;
                        transaction
                            .execute(
                                "DELETE FROM task_specs WHERE task_id = ?1",
                                params![task_id],
                            )
                            .map_err(|error| format!("delete Core task spec {task_id}: {error}"))?;
                        transaction
                            .execute("DELETE FROM logs WHERE task_id = ?1", params![task_id])
                            .map_err(|error| format!("delete Core task log {task_id}: {error}"))?;
                    }
                    CoreEvent::Ready { .. }
                    | CoreEvent::SettingsChanged { .. }
                    | CoreEvent::ClipboardOffer { .. }
                    | CoreEvent::HandoffOffered { .. }
                    | CoreEvent::HandoffResolved { .. }
                    | CoreEvent::UiShow { .. }
                    | CoreEvent::UiReady { .. }
                    | CoreEvent::Shutdown
                    | CoreEvent::Error { .. }
                    | CoreEvent::ProbeResult { .. }
                    | CoreEvent::CastDevices { .. }
                    | CoreEvent::UpdateAvailable { .. }
                    | CoreEvent::UpdateCurrent { .. }
                    | CoreEvent::UpdateReady { .. }
                    | CoreEvent::UpdateInstallStarted { .. }
                    | CoreEvent::UpdateInstallResult { .. }
                    | CoreEvent::DuplicateOffered { .. }
                    | CoreEvent::Toast { .. }
                    | CoreEvent::TaskLog { .. }
                    | CoreEvent::TaskExport { .. }
                    | CoreEvent::BrowserStatus { .. }
                    | CoreEvent::MediaPushRequested { .. }
                    | CoreEvent::MediaPushResolved { .. }
                    | CoreEvent::PowerActionPending { .. }
                    | CoreEvent::PowerActionCleared { .. }
                    | CoreEvent::CastSession { .. }
                    | CoreEvent::PlayerSession { .. } => {}
                }
                sync_event_side_rows(transaction, &envelope.event)?;
            }
            if let Some(spec) = spec {
                let task_id = events.iter().find_map(|event| match &event.event {
                    CoreEvent::TaskCreated { snapshot }
                    | CoreEvent::TaskUpdated { snapshot }
                    | CoreEvent::TaskProgress { snapshot } => Some(snapshot.task_id.as_str()),
                    _ => None,
                });
                if let Some(task_id) = task_id {
                    let json = serde_json::to_string(spec)
                        .map_err(|error| format!("encode Core task spec {task_id}: {error}"))?;
                    transaction
                        .execute(
                            "INSERT INTO task_specs(task_id, spec_json) VALUES (?1, ?2)\
                         ON CONFLICT(task_id) DO UPDATE SET spec_json = excluded.spec_json",
                            params![task_id, json],
                        )
                        .map_err(|error| format!("persist Core task spec {task_id}: {error}"))?;
                    if let Some(explicit) = explicit_proxy.as_ref() {
                        transaction
                            .execute(
                                "UPDATE task_specs SET explicit_proxy = ?2 WHERE task_id = ?1",
                                params![task_id, explicit.proxy],
                            )
                            .map_err(|error| {
                                format!("persist Core task explicit proxy {task_id}: {error}")
                            })?;
                    }
                }
            }
            if let Some(sequence) = events.iter().map(|event| event.sequence).max() {
                let sequence = i64::try_from(sequence)
                    .map_err(|_| "Core event checkpoint exceeds SQLite INTEGER range".to_string())?;
                transaction
                    .execute(
                        "INSERT INTO event_checkpoints(checkpoint_id, sequence) VALUES (1, ?1)\
                     ON CONFLICT(checkpoint_id) DO UPDATE SET sequence = MAX(sequence, excluded.sequence)",
                        params![sequence],
                    )
                    .map_err(|error| format!("persist Core event checkpoint: {error}"))?;
            }
            if let Some(settings) = settings {
                write_settings(transaction, settings)?;
            }
            Ok(())
        });
        if result.is_ok() && wrote_settings {
            self.bump_settings_version();
        }
        if result.is_ok() {
            for envelope in events {
                match &envelope.event {
                    CoreEvent::HandoffResolved {
                        handoff_id,
                        task_id: None,
                    } => {
                        self.remove_browser_export(handoff_id, false);
                    }
                    CoreEvent::TaskDeleted { task_id }
                        if self
                            .path()
                            .is_some_and(|db| db.with_file_name("browser-exports").is_dir()) =>
                    {
                        let id = self.connection.query_row(
                            "SELECT handoff_id FROM handoffs WHERE task_id = ?1 AND json_extract(public_json, '$.offer.local_source_path') IS NOT NULL",
                            [task_id], |row| row.get::<_, String>(0));
                        if let Ok(id) = id {
                            self.remove_browser_export(&id, false);
                        }
                    }
                    _ => {}
                }
            }
        }
        result
    }

    fn collect_browser_exports(&self) {
        let Some(dir) = self
            .path()
            .and_then(|db| hls_client::profile_paths::browser_export_dir(db).ok())
        else {
            return;
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(hls_client::profile_paths::browser_export_id)
            {
                self.remove_browser_export(id, true);
            }
        }
    }

    // Only release an owned export after commit. Completed tasks still support retry.
    fn remove_browser_export(&self, id: &str, startup: bool) {
        let name = format!("{id}.part");
        if hls_client::profile_paths::browser_export_id(&name).is_none() {
            return;
        }
        let Some(dir) = self
            .path()
            .and_then(|db| hls_client::profile_paths::browser_export_dir(db).ok())
        else {
            return;
        };
        let path = dir.join(name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return;
        };
        if !meta.is_file() || crate::output_path::is_link_metadata(&meta) {
            return;
        }
        let Ok(source) = path.canonicalize() else {
            return;
        };
        let row = self.connection.query_row(
            "SELECT status, json_extract(public_json, '$.offer.local_source_path') FROM handoffs WHERE handoff_id = ?1",
            [id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).optional();
        match row {
            Ok(Some((status, stored))) if status != "pending" && Path::new(&stored) == source => {}
            // A Host can be between creating a file and committing its offer.
            Ok(None)
                if startup
                    && meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age.as_secs() > 86400) => {}
            _ => return,
        }
        let used = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_specs WHERE json_extract(spec_json,'$.local_source_path') = ?1)
                 OR EXISTS(SELECT 1 FROM handoffs WHERE status='pending' AND json_extract(public_json,'$.offer.local_source_path') = ?1)",
            [source.to_string_lossy().as_ref()], |row| row.get::<_, bool>(0));
        if matches!(used, Ok(false)) && fs::remove_file(path).is_ok() {
            let _ = fs::remove_dir(dir);
        }
    }

    fn setting_json(&self, key: &str) -> Result<Option<String>, String> {
        self.connection
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("read Core setting {key}: {error}"))
    }

    fn setting_or<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
        fallback: T,
    ) -> Result<T, String> {
        let Some(raw) = self.setting_json(key)? else {
            return Ok(fallback);
        };
        Ok(match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                // Core 可跨启动器退出继续运行，诊断管道关闭不能使持锁线程 panic。
                let _ = writeln!(
                    std::io::stderr(),
                    "Core setting {key} is unreadable, using fallback: {error}"
                );
                fallback
            }
        })
    }

    pub fn theme_mode(&self) -> Result<String, String> {
        let mode = self.setting_string("theme_mode", "")?;
        if matches!(mode.as_str(), "system" | "light" | "dark") {
            return Ok(mode);
        }
        Ok("system".into())
    }

    pub fn setting_bool(&self, key: &str, fallback: bool) -> Result<bool, String> {
        self.setting_or(key, fallback)
    }

    pub fn setting_u64(&self, key: &str, fallback: u64) -> Result<u64, String> {
        self.setting_or(key, fallback)
    }

    pub fn setting_string(&self, key: &str, fallback: &str) -> Result<String, String> {
        // Queue profiles and credential lists are current structured settings;
        // their consumers parse the JSON text rather than a JSON string value.
        Ok(match self.setting_or(key, serde_json::Value::Null)? {
            serde_json::Value::Null => fallback.to_string(),
            serde_json::Value::String(value) => value,
            value => value.to_string(),
        })
    }

    pub fn set_setting<T: serde::Serialize>(&mut self, key: &str, value: T) -> Result<(), String> {
        self.set_settings(&BTreeMap::from([(
            key.to_string(),
            serde_json::to_value(value).map_err(|e| e.to_string())?,
        )]))
    }

    pub fn set_settings(
        &mut self,
        values: &BTreeMap<String, serde_json::Value>,
    ) -> Result<(), String> {
        let wrote_settings = !values.is_empty();
        let result = self.write_sanitized(values.clone(), |settings, transaction| {
            write_settings(transaction, &settings)
        });
        if result.is_ok() && wrote_settings {
            self.bump_settings_version();
        }
        result
    }

    /// Apply a credential mutation together with the settings that name it, as
    /// one transaction.
    ///
    /// Credentials and the settings that reference them live in different tables,
    /// so committing them with separate statements leaves a window where the
    /// setting points at a row that is already gone.  For a deletion that window
    /// is unrecoverable: the plaintext never reached the database, so the user
    /// has to retype the cookie.  `None` writes the settings alone, which is the
    /// legitimate case of clearing a reference that was already empty.
    pub fn apply_credential_with_settings(
        &mut self,
        write: Option<CredentialWrite<'_>>,
        settings: &BTreeMap<String, serde_json::Value>,
    ) -> Result<(), String> {
        let wrote_settings = !settings.is_empty();
        let result = self.commit_with_durability(true, settings.clone(), |settings, transaction| {
            match write {
                Some(CredentialWrite::Store {
                    credential_ref,
                    protected_blob,
                    kind,
                }) => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(i64::MAX as u128) as i64;
                    transaction.execute(
                        "INSERT INTO credentials(credential_ref, protected_blob, kind, created_at_ms)\n                         VALUES (?1, ?2, ?3, ?4)\n                         ON CONFLICT(credential_ref) DO UPDATE SET protected_blob = excluded.protected_blob, kind = excluded.kind, created_at_ms = excluded.created_at_ms",
                        params![credential_ref, protected_blob, kind, now],
                    ).map_err(|error| format!("store Core credential {credential_ref}: {error}"))?;
                }
                Some(CredentialWrite::Delete { credential_ref }) => {
                    transaction
                        .execute(
                            "DELETE FROM credentials WHERE credential_ref = ?1",
                            params![credential_ref],
                        )
                        .map_err(|error| {
                            format!("delete Core credential {credential_ref}: {error}")
                        })?;
                }
                None => {}
            }
            write_settings(transaction, &settings)
        });
        if result.is_ok() && wrote_settings {
            self.bump_settings_version();
        }
        result
    }

    pub fn store_credential(
        &mut self,
        credential_ref: &str,
        protected_blob: &str,
        kind: &str,
    ) -> Result<(), String> {
        self.apply_credential_with_settings(
            Some(CredentialWrite::Store {
                credential_ref,
                protected_blob,
                kind,
            }),
            &BTreeMap::new(),
        )
    }

    pub fn load_credential(&self, credential_ref: &str) -> Result<Option<String>, String> {
        self.connection
            .query_row(
                "SELECT protected_blob FROM credentials WHERE credential_ref = ?1",
                params![credential_ref],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("load Core credential {credential_ref}: {error}"))
    }

    pub fn delete_credential(&mut self, credential_ref: &str) -> Result<(), String> {
        self.apply_credential_with_settings(
            Some(CredentialWrite::Delete { credential_ref }),
            &BTreeMap::new(),
        )
    }

    pub fn default_cookie_configured(&self) -> Result<bool, String> {
        let Some(blob) = self.load_credential(DEFAULT_COOKIE_CREDENTIAL_REF)? else {
            return Ok(false);
        };
        if blob.trim().is_empty() {
            return Ok(false);
        }
        let Ok(plain) = crate::credentials::CredentialVault.unprotect(&blob) else {
            return Ok(false);
        };
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return Ok(false);
        };
        let has_cookie = value
            .get("cookie")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|cookie| !cookie.trim().is_empty());
        let has_headers = match value.get("request_headers") {
            Some(serde_json::Value::Object(map)) => !map.is_empty(),
            Some(serde_json::Value::String(raw)) => {
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw)
                    .is_ok_and(|map| !map.is_empty())
            }
            _ => false,
        };
        Ok(has_cookie || has_headers)
    }

    pub fn gc_orphan_credentials(&mut self, min_age_ms: i64) -> Result<usize, String> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        let cutoff_ms = now_ms.saturating_sub(min_age_ms.max(0));
        let candidates: Vec<String> = {
            let mut stmt = self
                .connection
                .prepare("SELECT credential_ref, kind, created_at_ms FROM credentials")
                .map_err(|e| format!("prepare credential GC scan: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| format!("query credentials for GC: {e}"))?;
            let mut out = Vec::new();
            for row in rows {
                let (cred_ref, kind, created_at_ms) =
                    row.map_err(|e| format!("read credential row for GC: {e}"))?;
                if matches!(
                    cred_ref.as_str(),
                    DEFAULT_COOKIE_CREDENTIAL_REF | SUBTITLE_API_KEY_CREDENTIAL_REF
                ) || matches!(kind.as_str(), "default_cookie" | "subtitle_api_key")
                {
                    continue;
                }
                if created_at_ms > cutoff_ms {
                    continue;
                }
                out.push(cred_ref);
            }
            out
        };
        if candidates.is_empty() {
            return Ok(0);
        }

        let mut referenced = std::collections::BTreeSet::new();

        // 1. Referenced by task_specs
        {
            let mut stmt = self
                .connection
                .prepare("SELECT spec_json, explicit_proxy FROM task_specs")
                .map_err(|e| format!("prepare task_specs GC scan: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(|e| format!("query task_specs for GC: {e}"))?;
            for row in rows {
                let (json, explicit_proxy) =
                    row.map_err(|e| format!("read task_specs row for GC: {e}"))?;
                if let Some(ep) = explicit_proxy {
                    if let Some(key) = crate::url_credentials::proxy_password_key(&ep) {
                        referenced.insert(key);
                    }
                }
                if let Ok(spec) = serde_json::from_str::<TaskSpec>(&json) {
                    if let Some(cred) = spec
                        .credential_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        referenced.insert(cred.to_string());
                    }
                    if let Some(replay) = spec
                        .replay_context_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        referenced.insert(replay.to_string());
                    }
                    if let Some(key) = crate::url_credentials::transfer_url_password_key(&spec.url)
                    {
                        referenced.insert(key);
                    }
                    if let Some(key) =
                        crate::url_credentials::transfer_url_password_key(&spec.audio_url)
                    {
                        referenced.insert(key);
                    }
                    for mirror in &spec.mirrors {
                        if let Some(key) = crate::url_credentials::transfer_url_password_key(mirror)
                        {
                            referenced.insert(key);
                        }
                    }
                    if let Some(key) = crate::url_credentials::proxy_password_key(&spec.proxy) {
                        referenced.insert(key);
                    }
                }
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
                    crate::url_credentials::collect_referenced_url_password_keys(
                        &val,
                        false,
                        &mut referenced,
                    );
                }
            }
        }

        // 2. Referenced by pending handoffs (BrowserHandoff & MediaPushRequest)
        {
            let mut stmt = self
                .connection
                .prepare("SELECT public_json FROM handoffs WHERE status = 'pending'")
                .map_err(|e| format!("prepare handoffs GC scan: {e}"))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| format!("query handoffs for GC: {e}"))?;
            for row in rows {
                let json = row.map_err(|e| format!("read handoff row for GC: {e}"))?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
                    crate::url_credentials::collect_referenced_url_password_keys(
                        &val,
                        false,
                        &mut referenced,
                    );
                }
            }
        }

        // 3. Referenced by settings (site_rules + all string/JSON values in settings)
        {
            let mut stmt = self
                .connection
                .prepare("SELECT key, value_json FROM settings")
                .map_err(|e| format!("prepare settings GC scan: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("query settings for GC: {e}"))?;
            for row in rows {
                let (key, raw_json) = row.map_err(|e| format!("read setting row for GC: {e}"))?;
                if key == "site_rules" {
                    let raw = serde_json::from_str::<String>(&raw_json)
                        .unwrap_or_else(|_| raw_json.clone());
                    for rule in crate::parse_site_rules(&raw) {
                        if !rule.credential_ref.trim().is_empty() {
                            referenced.insert(rule.credential_ref);
                        }
                        if let Some(pk) = crate::url_credentials::proxy_password_key(&rule.proxy) {
                            referenced.insert(pk);
                        }
                    }
                }
                let val = serde_json::from_str::<serde_json::Value>(&raw_json)
                    .unwrap_or(serde_json::Value::String(raw_json));
                crate::url_credentials::collect_referenced_url_password_keys(
                    &val,
                    true,
                    &mut referenced,
                );
            }
        }

        // 4. Referenced by crawl_projects
        {
            let mut stmt = self
                .connection
                .prepare("SELECT state_json FROM crawl_projects")
                .map_err(|e| format!("prepare crawl_projects GC scan: {e}"))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| format!("query crawl_projects for GC: {e}"))?;
            for row in rows {
                let json = row.map_err(|e| format!("read crawl_projects row for GC: {e}"))?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
                    crate::url_credentials::collect_referenced_url_password_keys(
                        &val,
                        false,
                        &mut referenced,
                    );
                }
            }
        }

        let to_delete: Vec<String> = candidates
            .into_iter()
            .filter(|cred_ref| !referenced.contains(cred_ref))
            .collect();
        if to_delete.is_empty() {
            return Ok(0);
        }

        let transaction = self
            .connection
            .transaction()
            .map_err(|e| format!("begin credential GC transaction: {e}"))?;
        let mut deleted = 0usize;
        for cred_ref in &to_delete {
            deleted += transaction
                .execute(
                    "DELETE FROM credentials WHERE credential_ref = ?1 AND created_at_ms <= ?2",
                    params![cred_ref, cutoff_ms],
                )
                .map_err(|e| format!("delete orphan credential {cred_ref}: {e}"))?;
        }
        transaction
            .commit()
            .map_err(|e| format!("commit credential GC transaction: {e}"))?;
        Ok(deleted)
    }

    pub fn save_handoff(
        &mut self,
        handoff_id: &str,
        handoff_json: &str,
        status: &str,
        task_id: Option<&str>,
        created_at_ms: u64,
    ) -> Result<(), String> {
        self.commit_with_durability(true, handoff_json.to_owned(), |json, transaction| {
            upsert_handoff_row(
                transaction,
                handoff_id,
                &json,
                status,
                task_id,
                created_at_ms,
            )
        })
    }

    pub fn load_handoffs(&self) -> Result<Vec<String>, String> {
        self.query_handoffs(None, None, false)
    }

    // Keep the indexed predicates visible to SQLite. Optional filters expressed
    // as "parameter IS NULL OR ..." force scans of the entire handoff history.
    fn handoff_filter(
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> String {
        let mut filter = String::from(if handoff_id.is_some() {
            "handoff_id = ?1"
        } else {
            "?1 IS NULL"
        });
        filter.push_str(if client_request_id.is_some() {
            " AND CASE WHEN json_valid(public_json) THEN json_extract(public_json, '$.request_id') END = ?2"
        } else {
            " AND ?2 IS NULL"
        });
        if pending_only {
            filter.push_str(" AND status = 'pending'");
        }
        filter
    }

    pub fn query_handoffs(
        &self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<String>, String> {
        let filter = Self::handoff_filter(handoff_id, client_request_id, pending_only);
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT public_json FROM handoffs WHERE {filter} ORDER BY created_at_ms, rowid"
            ))
            .map_err(|error| format!("prepare Core handoff restore: {error}"))?;
        let rows = statement
            .query_map(params![handoff_id, client_request_id], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| format!("query Core handoffs: {error}"))?;
        rows.map(|row| row.map_err(|error| format!("read Core handoff: {error}")))
            .collect()
    }

    pub fn query_handoffs_page(
        &self,
        handoff_id: Option<&str>,
        client_request_id: Option<&str>,
        pending_only: bool,
        after: Option<[i64; 2]>,
    ) -> Result<(Vec<String>, Option<[i64; 2]>), String> {
        let filter = Self::handoff_filter(handoff_id, client_request_id, pending_only);
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT created_at_ms, rowid, public_json FROM handoffs WHERE {filter} \
             AND (?3 IS NULL OR (created_at_ms, rowid) > (?3, ?4)) \
             ORDER BY created_at_ms, rowid LIMIT 65"
            ))
            .map_err(|error| format!("prepare Core handoff page: {error}"))?;
        let rows = statement
            .query_map(
                params![
                    handoff_id,
                    client_request_id,
                    after.map(|key| key[0]),
                    after.map(|key| key[1])
                ],
                |row| {
                    Ok((
                        [row.get::<_, i64>(0)?, row.get::<_, i64>(1)?],
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(|error| format!("query Core handoff page: {error}"))?;
        let mut items = Vec::new();
        let mut bytes = 0;
        let mut last = None;
        for row in rows {
            let (key, encoded) = row.map_err(|error| format!("read Core handoff page: {error}"))?;
            // IPC carries each saved JSON document as a string, so budget its
            // escaped wire size rather than database bytes or item count alone.
            let wire_bytes = serde_json::to_string(&encoded)
                .map_err(|error| error.to_string())?
                .len()
                + 1;
            if wire_bytes > crate::core_ipc::V7_PIPE_MAX_FRAME - 512 {
                return Err("接管记录超过单帧大小限制，无法读取".into());
            }
            if !items.is_empty() && (items.len() == 64 || bytes + wire_bytes > 1024 * 1024) {
                return Ok((items, last));
            }
            items.push(encoded);
            bytes += wire_bytes;
            last = Some(key);
        }
        Ok((items, None))
    }

    fn initialize(&mut self, existing_version: u32) -> Result<(), String> {
        #[cfg(not(windows))]
        self.connection.execute_batch(
            "ATTACH ':memory:' AS volatile_vault;
             CREATE TABLE volatile_vault.url_passwords(credential_ref TEXT PRIMARY KEY, password TEXT NOT NULL);"
        ).map_err(|e| e.to_string())?;
        let started = std::time::Instant::now();
        let profile = std::env::var_os("HLS_V7_STARTUP_PROFILE").is_some();
        let mark = |stage: &str| {
            if profile {
                eprintln!(
                    "core_sqlite_initialize stage={stage} elapsed_us={}",
                    started.elapsed().as_micros()
                );
            }
        };
        // 先应用既定同步策略，避免首次切换 WAL 时沿用 SQLite 默认 FULL 产生额外慢盘同步。
        self.connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;\
                 PRAGMA synchronous = NORMAL;\
                 PRAGMA journal_mode = WAL;",
            )
            .map_err(|error| format!("initialize Core pragmas: {error}"))?;
        mark("pragmas_ready");
        // 建表、索引和版本标记一次提交，避免慢盘上的逐表提交及失败后的半初始化状态。
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| format!("begin Core schema initialization: {error}"))?;
        transaction
            .execute_batch(schema::SCHEMA)
            .map_err(|error| format!("initialize Core schema: {error}"))?;
        // 同值赋值也会产生写事务；已是当前版本时，只补齐实际缺少的表和索引。
        if existing_version != CURRENT_SCHEMA_VERSION {
            transaction
                .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
                .map_err(|error| format!("set Core schema version: {error}"))?;
        }
        mark("schema_ready");
        transaction
            .commit()
            .map_err(|error| format!("commit Core schema: {error}"))?;
        mark("committed");
        Ok(())
    }

    pub(crate) fn task_explicit_proxy(&self, task_id: &str) -> Result<Option<String>, String> {
        self.connection
            .query_row(
                "SELECT explicit_proxy FROM task_specs WHERE task_id = ?1",
                params![task_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| format!("read Core task explicit proxy {task_id}: {error}"))
    }
}

fn write_settings(
    transaction: &Transaction<'_>,
    settings: &BTreeMap<String, serde_json::Value>,
) -> Result<(), String> {
    let proxy_change = settings.contains_key("proxy_url") || settings.contains_key("site_rules");
    let previous = if proxy_change {
        configured_proxy_keys(transaction)?
    } else {
        Default::default()
    };
    for (key, value) in settings {
        let encoded = serde_json::to_string(value)
            .map_err(|error| format!("encode Core setting {key}: {error}"))?;
        transaction.execute("INSERT INTO settings(key, value_json) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json", params![key, encoded])
            .map_err(|error| format!("write Core setting {key}: {error}"))?;
    }
    if !previous.is_empty() {
        let current = configured_proxy_keys(transaction)?;
        let mut removed: std::collections::BTreeSet<String> =
            previous.difference(&current).cloned().collect();
        if !removed.is_empty() {
            let mut referenced = std::collections::BTreeSet::new();
            // Queued tasks retain the selected proxy across changes to defaults.
            {
                let mut stmt = transaction
                    .prepare("SELECT spec_json, explicit_proxy FROM task_specs")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })
                    .map_err(|e| e.to_string())?;
                for row in rows {
                    let (json, explicit_proxy) = row.map_err(|e| e.to_string())?;
                    if let Some(ep) = explicit_proxy {
                        if let Some(key) = crate::url_credentials::proxy_password_key(&ep) {
                            referenced.insert(key);
                        }
                    }
                    if let Ok(spec) = serde_json::from_str::<TaskSpec>(&json) {
                        if let Some(key) = crate::url_credentials::proxy_password_key(&spec.proxy) {
                            referenced.insert(key);
                        }
                    }
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
                        crate::url_credentials::collect_referenced_url_password_keys(
                            &val,
                            false,
                            &mut referenced,
                        );
                    }
                }
            }
            // Pending handoffs, remaining settings, and crawl_projects may also reference proxy credentials.
            {
                let mut stmt = transaction
                    .prepare("SELECT public_json FROM handoffs WHERE status = 'pending'")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                for row in rows {
                    let json = row.map_err(|e| e.to_string())?;
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
                        crate::url_credentials::collect_referenced_url_password_keys(
                            &val,
                            false,
                            &mut referenced,
                        );
                    }
                }
            }
            {
                let mut stmt = transaction
                    .prepare("SELECT key, value_json FROM settings")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| e.to_string())?;
                for row in rows {
                    let (key, raw_json) = row.map_err(|e| e.to_string())?;
                    if key == "site_rules" {
                        let raw = serde_json::from_str::<String>(&raw_json)
                            .unwrap_or_else(|_| raw_json.clone());
                        for rule in crate::parse_site_rules(&raw) {
                            if let Some(pk) =
                                crate::url_credentials::proxy_password_key(&rule.proxy)
                            {
                                referenced.insert(pk);
                            }
                        }
                    }
                    let val = serde_json::from_str::<serde_json::Value>(&raw_json)
                        .unwrap_or(serde_json::Value::String(raw_json));
                    crate::url_credentials::collect_referenced_url_password_keys(
                        &val,
                        true,
                        &mut referenced,
                    );
                }
            }
            {
                let mut stmt = transaction
                    .prepare("SELECT state_json FROM crawl_projects")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                for row in rows {
                    let json = row.map_err(|e| e.to_string())?;
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) {
                        crate::url_credentials::collect_referenced_url_password_keys(
                            &val,
                            false,
                            &mut referenced,
                        );
                    }
                }
            }
            removed.retain(|key| !referenced.contains(key));
            #[cfg(windows)]
            let delete = "DELETE FROM credentials WHERE credential_ref=?1 AND kind='url_password'";
            #[cfg(not(windows))]
            let delete = "DELETE FROM volatile_vault.url_passwords WHERE credential_ref=?1";
            for key in &removed {
                transaction
                    .execute(delete, [key])
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

fn configured_proxy_keys(
    transaction: &Transaction<'_>,
) -> Result<std::collections::BTreeSet<String>, String> {
    let mut keys = std::collections::BTreeSet::new();
    let mut query = transaction
        .prepare("SELECT key, value_json FROM settings WHERE key IN ('proxy_url','site_rules')")
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (key, raw) = row.map_err(|e| e.to_string())?;
        let raw = serde_json::from_str::<String>(&raw).unwrap_or(raw);
        if key == "proxy_url" {
            keys.extend(crate::url_credentials::proxy_password_key(&raw));
        } else {
            keys.extend(
                crate::parse_site_rules(&raw)
                    .iter()
                    .filter_map(|rule| crate::url_credentials::proxy_password_key(&rule.proxy)),
            );
        }
    }
    Ok(keys)
}

pub(crate) fn is_durable_event(event: &CoreEvent) -> bool {
    match event {
        CoreEvent::TaskProgress { snapshot } => !snapshot
            .status_kind()
            .is_some_and(|status| status.is_transferring() || status.is_processing()),
        CoreEvent::Ready { .. }
        | CoreEvent::Toast { .. }
        | CoreEvent::PowerActionCleared { .. }
        | CoreEvent::ProbeResult { .. }
        | CoreEvent::TaskLog { .. }
        | CoreEvent::UiShow { .. }
        | CoreEvent::UiReady { .. }
        | CoreEvent::PlayerSession { .. }
        | CoreEvent::CastSession { .. }
        | CoreEvent::BrowserStatus { .. }
        | CoreEvent::Shutdown => false,
        _ => true,
    }
}

pub(crate) fn event_requires_store_write(event: &CoreEvent) -> bool {
    // BrowserHello only refreshes the in-memory connection timestamp. Like Ready,
    // its sequence is checkpointed by the next write or a clean shutdown.
    if is_durable_event(event) {
        return true;
    }
    matches!(
        event,
        CoreEvent::TaskCreated { .. }
            | CoreEvent::TaskUpdated { .. }
            | CoreEvent::TaskProgress { .. }
            | CoreEvent::TaskDeleted { .. }
            | CoreEvent::HandoffResolved { .. }
            | CoreEvent::MediaPushRequested { .. }
            | CoreEvent::MediaPushResolved { .. }
            | CoreEvent::PlayerSession { .. }
            | CoreEvent::CastSession { .. }
    )
}

fn sync_event_side_rows(transaction: &Transaction<'_>, event: &CoreEvent) -> Result<(), String> {
    match event {
        CoreEvent::HandoffResolved {
            handoff_id,
            task_id,
        } => {
            let status = if task_id.is_some() {
                "accepted"
            } else {
                "rejected"
            };
            let existing: Option<String> = transaction
                .query_row(
                    "SELECT public_json FROM handoffs WHERE handoff_id = ?1",
                    params![handoff_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| format!("load resolved handoff {handoff_id}: {error}"))?;
            let mut value = existing
                .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "id": handoff_id,
                        "created_at_ms": 0
                    })
                });
            if let Some(object) = value.as_object_mut() {
                object.insert("status".into(), serde_json::Value::String(status.into()));
                object.insert(
                    "task_id".into(),
                    task_id
                        .clone()
                        .map(serde_json::Value::String)
                        .unwrap_or(serde_json::Value::Null),
                );
            }
            let created_at_ms = value
                .get("created_at_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let json = serde_json::to_string(&value)
                .map_err(|error| format!("encode resolved handoff {handoff_id}: {error}"))?;
            upsert_handoff_row(
                transaction,
                handoff_id,
                &json,
                status,
                task_id.as_deref(),
                created_at_ms,
            )?;
        }
        CoreEvent::MediaPushRequested { request } | CoreEvent::MediaPushResolved { request } => {
            let json = serde_json::to_string(request)
                .map_err(|error| format!("encode media push {}: {error}", request.id))?;
            upsert_handoff_row(
                transaction,
                &request.id,
                &json,
                &request.status,
                None,
                request.created_at_ms,
            )?;
            // 播放服务已经持有内存快照；终态与清理凭据必须一同提交。
            if matches!(request.status.as_str(), "done" | "failed" | "canceled") {
                if let Some(credential_ref) = &request.credential_ref {
                    transaction
                        .execute(
                            "DELETE FROM credentials WHERE credential_ref = ?1",
                            params![credential_ref],
                        )
                        .map_err(|error| format!("delete media push credential: {error}"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn upsert_handoff_row(
    transaction: &Transaction<'_>,
    handoff_id: &str,
    public_json: &str,
    status: &str,
    task_id: Option<&str>,
    created_at_ms: u64,
) -> Result<(), String> {
    let created_at_ms = i64::try_from(created_at_ms)
        .map_err(|_| format!("Core handoff {handoff_id} timestamp exceeds SQLite INTEGER range"))?;
    transaction
        .execute(
            "INSERT INTO handoffs(handoff_id, public_json, status, task_id, created_at_ms)\
             VALUES (?1, ?2, ?3, ?4, ?5)\
             ON CONFLICT(handoff_id) DO UPDATE SET public_json = excluded.public_json, status = excluded.status, task_id = excluded.task_id",
            params![handoff_id, public_json, status, task_id, created_at_ms],
        )
        .map_err(|error| format!("save Core handoff {handoff_id}: {error}"))?;
    Ok(())
}

fn upsert_task(
    transaction: &Transaction<'_>,
    snapshot: &TaskSnapshot,
    sequence: u64,
) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let json = serde_json::to_string(snapshot)
        .map_err(|error| format!("encode Core task {}: {error}", snapshot.task_id))?;
    transaction
        .execute(
            r#"INSERT INTO tasks(task_id, snapshot_json, created_at_ms, updated_at_ms, event_sequence)
               VALUES (?1, ?2, ?3, ?3, ?4)
               ON CONFLICT(task_id) DO UPDATE SET
                 snapshot_json = excluded.snapshot_json,
                 updated_at_ms = excluded.updated_at_ms,
                 event_sequence = excluded.event_sequence"#,
            params![snapshot.task_id, json, now, i64::try_from(sequence).map_err(|_| format!("Core task {} event sequence exceeds SQLite INTEGER range", snapshot.task_id))?],
        )
        .map_err(|error| format!("persist Core task {}: {error}", snapshot.task_id))?;
    Ok(())
}

/// One periodic active-progress row handed to the progress writer.
#[derive(Debug, Clone)]
pub(crate) struct ProgressRow {
    pub snapshot: TaskSnapshot,
    pub sequence: u64,
}

/// Writes periodic progress rows on the progress writer's own connection.
///
/// Each row only *updates* an existing task whose stored `event_sequence` is
/// older than the row: a newer synchronous write (pause, failure, completion)
/// or a deletion that happened after the row was queued always wins, so the
/// off-lock write can never roll a task back or resurrect it. The log line is
/// appended only when the row was applied, which keeps the log order equal to
/// the event order. The event checkpoint is only raised (the sequences were
/// already covered by the Core's reservation before they were published).
pub(crate) fn write_progress_rows(
    connection: &mut Connection,
    rows: &[ProgressRow],
) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let transaction = connection
        .transaction()
        .map_err(|error| format!("begin Core progress write: {error}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let mut applied = 0;
    let mut highest = 0u64;
    for row in rows {
        let sequence = i64::try_from(row.sequence)
            .map_err(|_| "Core event sequence exceeds SQLite INTEGER range".to_string())?;
        let json = serde_json::to_string(&row.snapshot)
            .map_err(|error| format!("encode Core task {}: {error}", row.snapshot.task_id))?;
        let changed = transaction
            .execute(
                "UPDATE tasks SET snapshot_json = ?2, updated_at_ms = ?3, event_sequence = ?4 \
                 WHERE task_id = ?1 AND event_sequence < ?4",
                params![row.snapshot.task_id, json, now, sequence],
            )
            .map_err(|error| format!("persist Core task {}: {error}", row.snapshot.task_id))?;
        if changed == 1 {
            applied += 1;
            highest = highest.max(row.sequence);
            if let Some(line) = row.snapshot.log_tail.last() {
                append_task_log(&transaction, &row.snapshot, "progress", line)?;
            }
        }
    }
    if applied > 0 {
        transaction
            .execute(
                "INSERT INTO event_checkpoints(checkpoint_id, sequence) VALUES (1, ?1)\
                 ON CONFLICT(checkpoint_id) DO UPDATE SET sequence = MAX(sequence, excluded.sequence)",
                params![highest as i64],
            )
            .map_err(|error| format!("persist Core progress checkpoint: {error}"))?;
    }
    transaction
        .commit()
        .map_err(|error| format!("commit Core progress write: {error}"))?;
    Ok(applied)
}

fn append_task_log(
    transaction: &Transaction<'_>,
    snapshot: &TaskSnapshot,
    level: &str,
    message: &str,
) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let inserted = transaction
        .execute(
            "INSERT INTO logs(task_id, level, code, message, created_at_ms)\
             SELECT ?1, ?2, ?3, ?4, ?5\
             WHERE COALESCE((SELECT message FROM logs WHERE task_id = ?1 ORDER BY id DESC LIMIT 1), '') <> ?4",
            params![snapshot.task_id, level, snapshot.stage, message, now],
        )
        .map_err(|error| format!("append Core task log {}: {error}", snapshot.task_id))?;
    // 重复进度没有新增日志，500 条上限不变，无需再次扫描和裁剪。
    if inserted == 0 {
        return Ok(());
    }
    transaction
        .execute(
            "DELETE FROM logs WHERE task_id = ?1 AND id NOT IN (SELECT id FROM logs WHERE task_id = ?1 ORDER BY id DESC LIMIT 500)",
            params![snapshot.task_id],
        )
        .map_err(|error| format!("trim Core task log {}: {error}", snapshot.task_id))?;
    Ok(())
}

#[cfg(test)]
mod tests;
