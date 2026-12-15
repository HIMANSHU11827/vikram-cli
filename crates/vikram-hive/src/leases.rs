//! TTL-backed path/module leases persisted in `KernelStore::put_tuple` / `query_tuples`.

use crate::{HiveError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use tokio::sync::Mutex;
use tracing::debug;
use vikram_kernel::{BlackboardTuple, KernelStore};

pub const PATH_LEASES_SPACE: &str = "path_leases";
const PATH_LEASE_KIND: &str = "path_lease";

/// An active path/module lease persisted on the kernel blackboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathLease {
    pub id: String,
    pub holder: String,
    pub path: PathBuf,
    pub acquired_ms: u64,
    pub expires_ms: u64,
}

/// Coordinates exclusive write leases over workspace paths and directory prefixes.
#[derive(Debug)]
pub struct PathLeaseRegistry {
    store: KernelStore,
    mutex: Mutex<()>,
}

impl PathLeaseRegistry {
    /// Creates a new lease registry backed by `store` under tuple space `"path_leases"`.
    pub fn new(store: KernelStore) -> Self {
        Self {
            store,
            mutex: Mutex::new(()),
        }
    }

    /// Attempts to acquire leases on all `paths` for `holder` with TTL `ttl_ms`.
    ///
    /// Rejects if any unexpired lease held by a different holder overlaps (exact match or
    /// parent/child prefix relationship). Succeeds if conflicting leases are expired or
    /// owned by the same `holder`.
    pub async fn try_acquire(
        &self,
        holder: &str,
        paths: &[PathBuf],
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Vec<PathLease>> {
        self.try_acquire_inner(None, holder, paths, ttl_ms, now_ms)
            .await
    }

    /// Attempts to acquire leases on all `paths` for `holder`, normalizing relative paths
    /// against `repo_root` so relative and absolute representations of the same path overlap.
    pub async fn try_acquire_with_root(
        &self,
        repo_root: &Path,
        holder: &str,
        paths: &[PathBuf],
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Vec<PathLease>> {
        self.try_acquire_inner(Some(repo_root), holder, paths, ttl_ms, now_ms)
            .await
    }

    async fn try_acquire_inner(
        &self,
        repo_root: Option<&Path>,
        holder: &str,
        paths: &[PathBuf],
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Vec<PathLease>> {
        if holder.trim().is_empty() {
            return Err(HiveError::InvalidInput(
                "lease holder must not be empty".to_owned(),
            ));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let normalized: BTreeSet<PathBuf> = paths
            .iter()
            .map(|p| normalize_for_root(p, repo_root))
            .collect();
        let _guard = self.mutex.lock().await;

        let active = self
            .store
            .query_tuples(PATH_LEASES_SPACE, Some(PATH_LEASE_KIND), now_ms)
            .await?;

        for tuple in &active {
            if tuple.owner == holder {
                continue;
            }
            let existing: PathLease = serde_json::from_value(tuple.payload.clone())?;
            let existing_norm = normalize_for_root(&existing.path, repo_root);
            for req in &normalized {
                if Self::paths_overlap(&existing_norm, req, repo_root) {
                    debug!(
                        holder,
                        conflict_holder = %existing.holder,
                        requested = %req.display(),
                        existing = %existing_norm.display(),
                        "path lease conflict"
                    );
                    return Err(HiveError::LeaseConflict {
                        path: req.clone(),
                        holder: existing.holder,
                        expires_ms: existing.expires_ms,
                    });
                }
            }
        }

        let expires_ms = now_ms.saturating_add(ttl_ms).min(i64::MAX as u64);
        let mut acquired = Vec::with_capacity(normalized.len());
        for req in normalized {
            let id = lease_tuple_id(holder, &req);
            let lease = PathLease {
                id: id.clone(),
                holder: holder.to_owned(),
                path: req,
                acquired_ms: now_ms,
                expires_ms,
            };
            let tuple = BlackboardTuple {
                id,
                space: PATH_LEASES_SPACE.to_owned(),
                kind: PATH_LEASE_KIND.to_owned(),
                payload: serde_json::to_value(&lease)?,
                owner: holder.to_owned(),
                expires_ms,
                created_ms: now_ms,
            };
            self.store.put_tuple(tuple).await?;
            acquired.push(lease);
        }

        Ok(acquired)
    }

    /// Releases all active path leases currently held by `holder`.
    pub async fn release(&self, holder: &str, now_ms: u64) -> Result<usize> {
        let _guard = self.mutex.lock().await;
        let active = self
            .store
            .query_tuples(PATH_LEASES_SPACE, Some(PATH_LEASE_KIND), now_ms)
            .await?;

        let mut released = 0usize;
        for mut tuple in active {
            if tuple.owner == holder {
                // Setting `expires_ms = 0` ensures `query_tuples(..., now)` excludes it immediately.
                tuple.expires_ms = 0;
                self.store.put_tuple(tuple).await?;
                released += 1;
            }
        }
        Ok(released)
    }

    /// Lists all active (unexpired at `now_ms`) leases in `"path_leases"`.
    pub async fn active_leases(&self, now_ms: u64) -> Result<Vec<PathLease>> {
        let tuples = self
            .store
            .query_tuples(PATH_LEASES_SPACE, Some(PATH_LEASE_KIND), now_ms)
            .await?;
        let mut out = Vec::with_capacity(tuples.len());
        for tuple in tuples {
            out.push(serde_json::from_value(tuple.payload)?);
        }
        Ok(out)
    }

    /// Returns `true` if `a` and `b` overlap (same path or ancestor/descendant), optionally
    /// normalizing relative paths against `repo_root`.
    pub fn paths_overlap(a: &Path, b: &Path, repo_root: Option<&Path>) -> bool {
        let norm_a = normalize_for_root(a, repo_root);
        let norm_b = normalize_for_root(b, repo_root);
        if norm_a.is_absolute() != norm_b.is_absolute() {
            return false;
        }
        norm_a.starts_with(&norm_b) || norm_b.starts_with(&norm_a)
    }
}

fn lease_tuple_id(holder: &str, path: &Path) -> String {
    format!("path_lease:{holder}:{}", path.to_string_lossy())
}

pub(crate) fn normalize_for_root(path: &Path, repo_root: Option<&Path>) -> PathBuf {
    match repo_root {
        Some(root) if path.is_relative() => normalize_path(&root.join(path)),
        _ => normalize_path(path),
    }
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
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
