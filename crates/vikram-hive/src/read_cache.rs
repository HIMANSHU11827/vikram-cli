//! TTL-backed read-only discovery cache on `KernelStore` blackboard tuples.

use crate::{HiveError, NEVER_EXPIRES_MS, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use vikram_kernel::{BlackboardTuple, KernelStore, now_ms};

pub const READ_CACHE_SPACE: &str = "read_cache";
const READ_CACHE_KIND: &str = "read";

/// Point-in-time statistics for a [`BlackboardReadCache`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlackboardReadCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
}

impl BlackboardReadCacheStats {
    /// Returns the cache hit rate in `[0.0, 1.0]`, or `0.0` when no lookups have occurred.
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits.saturating_add(self.misses);
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

#[derive(Debug, Default)]
struct CacheMetrics {
    hits: AtomicU64,
    misses: AtomicU64,
    entries: Mutex<HashMap<String, u64>>,
}

/// Shared read-only discovery cache backed by `KernelStore` blackboard tuples.
///
/// Allows parallel Agents and Bots to share read-only search/discovery findings
/// without repeating identical expensive work.
#[derive(Debug, Clone)]
pub struct BlackboardReadCache {
    store: KernelStore,
    metrics: Arc<CacheMetrics>,
}

impl BlackboardReadCache {
    /// Creates a [`BlackboardReadCache`] backed by `store`.
    pub fn new(store: KernelStore) -> Self {
        Self {
            store,
            metrics: Arc::new(CacheMetrics::default()),
        }
    }

    /// Stores `value` under `key` for `ttl_ms` milliseconds.
    pub async fn put(&self, key: &str, owner: &str, value: Value, ttl_ms: u64) -> Result<()> {
        if key.trim().is_empty() {
            return Err(HiveError::InvalidInput(
                "read_cache key must not be empty".to_owned(),
            ));
        }
        let now = now_ms();
        let expires_ms = now.saturating_add(ttl_ms).min(NEVER_EXPIRES_MS);
        let tuple = BlackboardTuple {
            id: tuple_id(key),
            space: READ_CACHE_SPACE.to_owned(),
            kind: READ_CACHE_KIND.to_owned(),
            payload: value,
            owner: owner.to_owned(),
            expires_ms,
            created_ms: now,
        };
        self.store.put_tuple(tuple).await?;
        let mut entries = self
            .metrics
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if expires_ms > now {
            entries.insert(key.to_owned(), expires_ms);
        } else {
            entries.remove(key);
        }
        Ok(())
    }

    /// Retrieves the cached value for `key` if present and not expired (`expires_ms > now_ms()`).
    pub async fn get(&self, key: &str) -> Result<Option<Value>> {
        if key.trim().is_empty() {
            self.metrics.misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let now = now_ms();
        let tuples = self
            .store
            .query_tuples(READ_CACHE_SPACE, Some(READ_CACHE_KIND), now)
            .await?;
        let target_id = tuple_id(key);
        for tuple in tuples {
            if tuple.id == target_id && tuple.expires_ms > now {
                self.metrics.hits.fetch_add(1, Ordering::Relaxed);
                let mut entries = self
                    .metrics
                    .entries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                entries.insert(key.to_owned(), tuple.expires_ms);
                return Ok(Some(tuple.payload));
            }
        }
        self.metrics.misses.fetch_add(1, Ordering::Relaxed);
        let mut entries = self
            .metrics
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.remove(key);
        Ok(None)
    }

    /// Invalidates any cached entry for `key`.
    pub async fn invalidate(&self, key: &str) -> Result<()> {
        if key.trim().is_empty() {
            return Ok(());
        }
        self.store.delete_tuple(&tuple_id(key)).await?;
        let mut entries = self
            .metrics
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.remove(key);
        Ok(())
    }

    /// Returns point-in-time cache statistics (`hits`, `misses`, and active `entries`).
    pub fn stats(&self) -> BlackboardReadCacheStats {
        let now = now_ms();
        let mut entries = self
            .metrics
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, &mut expires_ms| expires_ms > now);
        BlackboardReadCacheStats {
            hits: self.metrics.hits.load(Ordering::Relaxed),
            misses: self.metrics.misses.load(Ordering::Relaxed),
            entries: entries.len(),
        }
    }
}

fn tuple_id(key: &str) -> String {
    format!("read_cache:{key}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use vikram_kernel::KernelStore;

    #[tokio::test]
    async fn read_cache_hit_overwrite_and_ttl_expiry() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let cache = BlackboardReadCache::new(store);

        assert_eq!(cache.get("missing-key").await.unwrap(), None);

        cache
            .put("repo:symbols", "bot-1", json!({"count": 3}), 60_000)
            .await
            .unwrap();
        assert_eq!(
            cache.get("repo:symbols").await.unwrap(),
            Some(json!({"count": 3}))
        );

        // Overwrite existing key with a new value.
        cache
            .put("repo:symbols", "bot-2", json!({"count": 7}), 60_000)
            .await
            .unwrap();
        assert_eq!(
            cache.get("repo:symbols").await.unwrap(),
            Some(json!({"count": 7}))
        );

        // Zero TTL expires immediately (expires_ms == now_ms, not > now_ms).
        cache
            .put("ephemeral:zero", "bot-1", json!("gone"), 0)
            .await
            .unwrap();
        assert_eq!(cache.get("ephemeral:zero").await.unwrap(), None);

        // Short TTL expires after sleeping past ttl_ms.
        cache
            .put("ephemeral:short", "bot-1", json!({"ok": true}), 20)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(cache.get("ephemeral:short").await.unwrap(), None);
    }

    #[tokio::test]
    async fn read_cache_rejects_empty_key() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let cache = BlackboardReadCache::new(store);

        let err = cache
            .put("   ", "bot-1", json!(1), 1_000)
            .await
            .unwrap_err();
        assert!(matches!(err, HiveError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn read_cache_stats_track_empty_hit_miss_and_invalidate() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let cache = BlackboardReadCache::new(store);

        // Empty state: zero hits/misses/entries and zero-division-safe hit_rate().
        let empty = cache.stats();
        assert_eq!(
            empty,
            BlackboardReadCacheStats {
                hits: 0,
                misses: 0,
                entries: 0,
            }
        );
        assert_eq!(empty.hit_rate(), 0.0);

        // Miss state.
        assert_eq!(cache.get("missing").await.unwrap(), None);
        let after_miss = cache.stats();
        assert_eq!(after_miss.hits, 0);
        assert_eq!(after_miss.misses, 1);
        assert_eq!(after_miss.entries, 0);
        assert_eq!(after_miss.hit_rate(), 0.0);

        // Put and hit state (overwrite should not double-count entries).
        cache
            .put("k1", "bot-1", json!({"v": 1}), 60_000)
            .await
            .unwrap();
        cache
            .put("k1", "bot-2", json!({"v": 2}), 60_000)
            .await
            .unwrap();
        assert_eq!(cache.get("k1").await.unwrap(), Some(json!({"v": 2})));
        let after_hit = cache.stats();
        assert_eq!(after_hit.hits, 1);
        assert_eq!(after_hit.misses, 1);
        assert_eq!(after_hit.entries, 1);
        assert!((after_hit.hit_rate() - 0.5).abs() < f64::EPSILON);

        // Second hit updates hit_rate cleanly.
        assert_eq!(cache.get("k1").await.unwrap(), Some(json!({"v": 2})));
        let after_second_hit = cache.stats();
        assert_eq!(after_second_hit.hits, 2);
        assert_eq!(after_second_hit.misses, 1);
        assert_eq!(after_second_hit.entries, 1);
        assert!((after_second_hit.hit_rate() - (2.0 / 3.0)).abs() < 1e-12);

        // Invalidate removes entry; subsequent get records a miss.
        cache.invalidate("k1").await.unwrap();
        let after_invalidate = cache.stats();
        assert_eq!(after_invalidate.hits, 2);
        assert_eq!(after_invalidate.misses, 1);
        assert_eq!(after_invalidate.entries, 0);

        assert_eq!(cache.get("k1").await.unwrap(), None);
        let after_invalidated_get = cache.stats();
        assert_eq!(after_invalidated_get.hits, 2);
        assert_eq!(after_invalidated_get.misses, 2);
        assert_eq!(after_invalidated_get.entries, 0);
        assert!((after_invalidated_get.hit_rate() - 0.5).abs() < f64::EPSILON);
    }
}
