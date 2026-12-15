//! Scoped per-workspace path locking and file freshness stamp tracking.
//!
//! Zero process-global `OnceLock` state: every table and tracker is owned by
//! a session or workspace scope and shared via `Arc`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::UNIX_EPOCH;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Deadlock-free lexicographically sorted path lock table.
#[derive(Debug, Default)]
pub struct PathLockTable {
    locks: AsyncMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>,
}

impl PathLockTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires exclusive guards for `paths` in deduplicated, lexicographically
    /// sorted order to prevent AB/BA deadlocks.
    pub async fn acquire_sorted(&self, paths: &[PathBuf]) -> Vec<OwnedMutexGuard<()>> {
        if paths.is_empty() {
            return Vec::new();
        }

        let sorted_unique: BTreeSet<PathBuf> = paths.iter().map(|p| normalize_key(p)).collect();

        let mutexes: Vec<Arc<AsyncMutex<()>>> = {
            let mut map = self.locks.lock().await;
            sorted_unique
                .into_iter()
                .map(|path| {
                    map.entry(path)
                        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                        .clone()
                })
                .collect()
        };

        let mut guards = Vec::with_capacity(mutexes.len());
        for mtx in mutexes {
            guards.push(mtx.lock_owned().await);
        }
        guards
    }
}

/// Snapshot of a file's size and modification time at read time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified_ms: u64,
}

impl FileStamp {
    pub fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            len: meta.len(),
            modified_ms,
        }
    }
}

/// Scoped tracker for `(session_id, path) -> FileStamp` stale-read detection.
#[derive(Debug, Default)]
pub struct FileStampTracker {
    stamps: StdMutex<HashMap<(String, PathBuf), FileStamp>>,
}

impl FileStampTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads file metadata from disk and records `(len, modified_ms)` for `(session_id, path)`.
    pub fn record_read(&self, session_id: &str, path: &Path) -> std::io::Result<FileStamp> {
        let meta = std::fs::metadata(path)?;
        let stamp = FileStamp::from_metadata(&meta);
        self.record_stamp(session_id, path, stamp);
        Ok(stamp)
    }

    /// Records an explicit `FileStamp` for `(session_id, path)`.
    pub fn record_stamp(&self, session_id: &str, path: &Path, stamp: FileStamp) {
        let key = (session_id.to_owned(), normalize_key(path));
        let mut guard = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, stamp);
    }

    /// Returns the last recorded stamp for `(session_id, path)`, if any.
    pub fn get(&self, session_id: &str, path: &Path) -> Option<FileStamp> {
        let key = (session_id.to_owned(), normalize_key(path));
        let guard = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&key).copied()
    }

    /// Checks whether the file on disk still matches the stamp recorded for `(session_id, path)`.
    /// Returns `Ok(false)` if no prior read was recorded or if the file changed.
    pub fn check_fresh(&self, session_id: &str, path: &Path) -> std::io::Result<bool> {
        let Some(recorded) = self.get(session_id, path) else {
            return Ok(false);
        };
        let meta = std::fs::metadata(path)?;
        let current = FileStamp::from_metadata(&meta);
        Ok(current == recorded)
    }
}

fn normalize_key(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn sorted_lock_acquisition_deduplicates_and_serializes() {
        let table = Arc::new(PathLockTable::new());
        let a = PathBuf::from("/tmp/a.rs");
        let b = PathBuf::from("/tmp/b.rs");

        // Duplicate paths in reverse order must not self-deadlock.
        let guards = table
            .acquire_sorted(&[b.clone(), a.clone(), b.clone()])
            .await;
        assert_eq!(guards.len(), 2);
        drop(guards);

        let guards2 = table.acquire_sorted(&[a, b]).await;
        assert_eq!(guards2.len(), 2);
    }

    #[test]
    fn file_stamp_tracker_detects_modifications() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("demo.txt");
        std::fs::write(&file, b"hello").unwrap();

        let tracker = FileStampTracker::new();
        assert!(!tracker.check_fresh("s1", &file).unwrap());

        tracker.record_read("s1", &file).unwrap();
        assert!(tracker.check_fresh("s1", &file).unwrap());

        std::fs::write(&file, b"hello world!").unwrap();
        assert!(!tracker.check_fresh("s1", &file).unwrap());
    }
}
