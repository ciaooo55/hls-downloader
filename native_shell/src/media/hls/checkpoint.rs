//! Checkpoint.

use super::*;

pub(super) struct VodCheckpoint {
    pub(super) records: HashMap<String, (String, u64)>,
}

impl VodCheckpoint {
    pub(super) fn load(task_dir: &Path) -> Self {
        let Ok(text) = fs::read_to_string(task_dir.join("vod_segments.json")) else {
            return Self {
                records: HashMap::new(),
            };
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Self {
                records: HashMap::new(),
            };
        };
        if value.get("version").and_then(|item| item.as_u64()) != Some(1) {
            return Self {
                records: HashMap::new(),
            };
        }
        let mut records = HashMap::new();
        if let Some(map) = value.get("segments").and_then(|item| item.as_object()) {
            for (slot, record) in map {
                let identity = record
                    .get("identity")
                    .and_then(|item| item.as_str())
                    .unwrap_or("")
                    .to_string();
                let size = record
                    .get("size")
                    .and_then(|item| item.as_u64())
                    .unwrap_or(0);
                if !identity.is_empty() && size > 0 {
                    records.insert(slot.clone(), (identity, size));
                }
            }
        }
        Self { records }
    }

    // Test-only helper: it distinguishes "no record at all" from "a record that
    // belongs to a different segment", which `can_reuse` deliberately reports the
    // same way.
    pub(super) fn can_reuse(&self, slot: usize, identity: &str, size: u64) -> bool {
        if size == 0 {
            return false;
        }
        match self.records.get(&slot.to_string()) {
            Some((saved, saved_size)) => saved == identity && *saved_size == size,
            // No record means nothing vouches for this file, which is not the
            // same as "it is fine".
            None => false,
        }
    }

    /// Drops the record of a slot that is about to be downloaded again.
    pub(super) fn forget(&mut self, slot: usize) -> bool {
        self.records.remove(&slot.to_string()).is_some()
    }

    pub(super) fn remember(&mut self, slot: usize, identity: &str, size: u64) {
        if identity.is_empty() || size == 0 {
            return;
        }
        self.records
            .insert(slot.to_string(), (identity.to_string(), size));
    }

    pub(super) fn save(&self, task_dir: &Path) -> Result<(), String> {
        let mut segments = serde_json::Map::new();
        for (slot, (identity, size)) in &self.records {
            segments.insert(
                slot.clone(),
                serde_json::json!({ "identity": identity, "size": size }),
            );
        }
        let payload = serde_json::json!({
            "version": 1,
            "segments": segments,
        });
        write_text_atomic(&task_dir.join("vod_segments.json"), &payload.to_string())
    }
}

pub(crate) fn vod_segment_identity(
    segment: &Segment,
    sequence: u64,
    key: Option<&MediaKey>,
    map_uri: Option<&str>,
) -> String {
    let range = match segment.byterange {
        Some((offset, length)) => serde_json::json!([offset, length]),
        None => serde_json::Value::Null,
    };
    let payload = serde_json::json!({
        "discontinuity": segment.discontinuity,
        "duration": (segment.duration * 1_000_000.0).round() / 1_000_000.0,
        "init": stable_media_url(map_uri.unwrap_or("")),
        "key": stable_media_url(key.map(|item| item.uri.as_str()).unwrap_or("")),
        "key_method": key.map(|item| item.method.as_str()),
        "iv": key.map(|item| hex::encode(&item.iv.unwrap_or_else(|| sequence_iv(sequence)))),
        "part_index": segment.part_index,
        "range": range,
        "sequence": sequence,
        "url": stable_media_url(&segment.uri),
    });
    crate::crypto_lite::sha256_hex(payload.to_string().as_bytes())
}
