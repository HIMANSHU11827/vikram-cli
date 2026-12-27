//! SQLite WAL checkpoint valve — defers `wal_autocheckpoint` during bulk
//! indexing and checkpoints cleanly when WAL growth passes a threshold.

use crate::Result;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

/// Default soft WAL growth threshold (256 MiB).
pub const DEFAULT_WAL_VALVE_BYTES: u64 = 256 * 1024 * 1024;

/// Bounds WAL growth while auto-checkpointing is deferred during bulk indexing.
pub struct WalCheckpointValve {
    wal_path: PathBuf,
    soft_bytes: u64,
    size_at_last_full_backfill: u64,
    prev_autocheckpoint: Option<i64>,
    checkpoints_triggered: usize,
}

impl WalCheckpointValve {
    /// Create a new valve watching `<db_path>-wal` with the given soft threshold in bytes.
    pub fn new(db_path: &Path, soft_bytes: u64) -> Self {
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        Self {
            wal_path: PathBuf::from(wal_os),
            soft_bytes: soft_bytes.max(1),
            size_at_last_full_backfill: 0,
            prev_autocheckpoint: None,
            checkpoints_triggered: 0,
        }
    }

    /// Create a valve with the default 256 MiB soft threshold.
    pub fn with_default_threshold(db_path: &Path) -> Self {
        Self::new(db_path, DEFAULT_WAL_VALVE_BYTES)
    }

    /// Current WAL file size in bytes (0 if absent).
    pub fn wal_size_bytes(&self) -> u64 {
        fs::metadata(&self.wal_path).map(|m| m.len()).unwrap_or(0)
    }

    /// Un-backfilled WAL growth beyond the last full backfill baseline.
    pub fn growth_bytes(&self) -> u64 {
        self.wal_size_bytes()
            .saturating_sub(self.size_at_last_full_backfill)
    }

    /// Number of threshold-triggered checkpoints executed by this valve.
    pub fn checkpoints_triggered(&self) -> usize {
        self.checkpoints_triggered
    }

    /// Defer `wal_autocheckpoint` and record the baseline WAL size.
    pub fn begin_bulk(&mut self, conn: &Connection) -> Result<()> {
        let prev: i64 = conn
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .unwrap_or(1000);
        self.prev_autocheckpoint = Some(prev);
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.pragma_update(None, "wal_autocheckpoint", 0)?;
        self.size_at_last_full_backfill = self.wal_size_bytes();
        Ok(())
    }

    /// If WAL growth has reached `soft_bytes`, run a checkpoint and refresh the baseline
    /// when all frames are backfilled. Returns `true` if a checkpoint ran.
    pub fn maybe_checkpoint(&mut self, conn: &Connection) -> Result<bool> {
        if self.growth_bytes() < self.soft_bytes {
            return Ok(false);
        }
        let (_busy, log, checkpointed): (i64, i64, i64) =
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        self.checkpoints_triggered += 1;
        if log == checkpointed {
            self.size_at_last_full_backfill = self.wal_size_bytes();
        }
        Ok(true)
    }

    /// Flush remaining WAL frames and restore the previous `wal_autocheckpoint` setting.
    pub fn finish_bulk(&mut self, conn: &Connection) -> Result<()> {
        let res = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        });
        if let Ok((_busy, log, checkpointed)) = res
            && log == checkpointed
        {
            self.size_at_last_full_backfill = self.wal_size_bytes();
        }
        let restore = self.prev_autocheckpoint.take().unwrap_or(1000);
        conn.pragma_update(None, "wal_autocheckpoint", restore)?;
        Ok(())
    }
}
