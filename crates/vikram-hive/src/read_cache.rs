//! TTL-backed read-only discovery cache on `KernelStore` blackboard tuples.

use crate::{HiveError, NEVER_EXPIRES_MS, Result};
use serde_json::Value;
use vikram_kernel::{BlackboardTuple, KernelStore, now_ms};

pub const READ_CACHE_SPACE: &str = "read_cache";
const READ_CACHE_KIND: &str = "read";

/// Shared read-only discovery cache backed by `KernelStore` blackboard tuples.
///
/// Allows parallel Agents and Bots to share read-only search/discovery findings
/// without repeating identical expensive work.
#[derive(Debug, Clone)]
pub struct BlackboardReadCache {
    store: KernelStore,
}

impl BlackboardReadCache {
    /// Creates a [`BlackboardReadCache`] backed by `store`.
    pub fn new(store: KernelStore) -> Self {
        Self { store }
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
        Ok(())
    }

    /// Retrieves the cached value for `key` if present and not expired (`expires_ms > now_ms()`).
    pub async fn get(&self, key: &str) -> Result<Option<Value>> {
        if key.trim().is_empty() {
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
                return Ok(Some(tuple.payload));
            }
        }
        Ok(None)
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
}
