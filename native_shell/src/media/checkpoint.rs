//! Durable media state and bounded segment group commits.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// VOD segment group commit: landed segments are fsynced in batches of at most
/// this many files, bytes, or age, then handed to the checkpoint callback.
const SEGMENT_COMMIT_MAX_FILES: usize = 32;
const SEGMENT_COMMIT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const SEGMENT_COMMIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Default)]
pub(super) struct SegmentBatch<T = PathBuf> {
    files: Vec<T>,
    bytes: u64,
    oldest: Option<std::time::Instant>,
}

impl<T> SegmentBatch<T> {
    /// Adds a landed segment; returns the batch to commit when one is due.
    pub(super) fn push(&mut self, path: T, bytes: u64) -> Option<Vec<T>> {
        self.files.push(path);
        self.bytes = self.bytes.saturating_add(bytes);
        let oldest = *self.oldest.get_or_insert_with(std::time::Instant::now);
        let due = self.files.len() >= SEGMENT_COMMIT_MAX_FILES
            || self.bytes >= SEGMENT_COMMIT_MAX_BYTES
            || oldest.elapsed() >= SEGMENT_COMMIT_INTERVAL;
        due.then(|| self.take())
    }

    pub(super) fn remaining(&self) -> Option<std::time::Duration> {
        self.oldest
            .map(|oldest| SEGMENT_COMMIT_INTERVAL.saturating_sub(oldest.elapsed()))
    }

    pub(super) fn take(&mut self) -> Vec<T> {
        self.bytes = 0;
        self.oldest = None;
        std::mem::take(&mut self.files)
    }
}

/// Flushes already-published segment files to stable storage. On Unix the
/// containing directories are synced too, so the renames survive power loss.
pub(super) fn sync_segment_files(paths: &[PathBuf]) -> Result<(), String> {
    for path in paths {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.sync_data())
            .map_err(|error| format!("同步媒体分片失败 {}: {error}", path.display()))?;
    }
    #[cfg(unix)]
    {
        let parents: BTreeSet<&Path> = paths.iter().filter_map(|path| path.parent()).collect();
        for parent in parents {
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|error| format!("同步媒体分片目录失败 {}: {error}", parent.display()))?;
        }
    }
    Ok(())
}

pub(super) fn write_text_atomic(path: &Path, text: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "媒体状态路径缺少父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "媒体状态路径无效".to_string())?;
    let temporary = parent.join(format!(".{name}.tmp"));
    let mut file = fs::File::create(&temporary).map_err(|error| error.to_string())?;
    file.write_all(text.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|error| error.to_string())?;
    drop(file);
    crate::atomic_replace::replace_file(&temporary, path).map_err(|error| error.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn segment_group_commit_is_bounded_by_count_bytes_and_age() {
        let mut batch = SegmentBatch::default();
        for index in 0..SEGMENT_COMMIT_MAX_FILES - 1 {
            assert!(batch
                .push(PathBuf::from(format!("{index}.ts")), 1)
                .is_none());
        }
        let due = batch.push(PathBuf::from("last.ts"), 1).unwrap();
        assert_eq!(due.len(), SEGMENT_COMMIT_MAX_FILES);
        assert!(batch.files.is_empty() && batch.oldest.is_none());
        let due = batch
            .push(PathBuf::from("big.ts"), SEGMENT_COMMIT_MAX_BYTES)
            .unwrap();
        assert_eq!(due, vec![PathBuf::from("big.ts")]);
        assert!(batch.push(PathBuf::from("a.ts"), 1).is_none());
        batch.oldest = Some(
            std::time::Instant::now()
                .checked_sub(SEGMENT_COMMIT_INTERVAL)
                .unwrap(),
        );
        assert_eq!(batch.push(PathBuf::from("b.ts"), 1).unwrap().len(), 2);
    }
}
