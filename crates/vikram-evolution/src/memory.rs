use crate::error::Result;
use crate::redact::sanitize_for_storage;
use crate::store::{EvolutionStore, find_memory_conn, mark_memory_used_conn, save_memory_conn};
use crate::types::{KnowledgeStatus, MemoryEntry, MemoryLayer, gen_id, now_ms};

pub struct LayeredMemory {
    store: EvolutionStore,
}

impl LayeredMemory {
    pub fn new(store: EvolutionStore) -> Self {
        Self { store }
    }
    pub fn store(&self) -> &EvolutionStore {
        &self.store
    }

    /// Remember a fact. Dedups by (layer, scope, key) among *live* entries.
    ///
    /// Supersession is a new entry replacing an old one: when an existing
    /// live entry loses the conflict, a fresh entry (new id) is created
    /// and the old one is marked `superseded_by = <new id>`. The old
    /// entry is never edited into its own replacement — previously the
    /// losing entry was overwritten in place while its provenance claimed
    /// it had been superseded, leaving `superseded_by` unset (or, with a
    /// naive fix, pointing at itself). Superseded entries disappear from
    /// `recall`/`list` (filtered in SQL) but stay readable via
    /// `get_by_id` for audit.
    #[allow(clippy::too_many_arguments)]
    pub fn remember(
        &self,
        layer: MemoryLayer,
        scope: &str,
        key: &str,
        value: &str,
        status: KnowledgeStatus,
        confidence: f32,
        source: Option<&str>,
        provenance: &str,
    ) -> Result<MemoryEntry> {
        self.remember_with_expiry(
            layer, scope, key, value, status, confidence, source, provenance, None,
        )
    }

    /// Like [`Self::remember`], with an optional expiry timestamp (ms).
    #[allow(clippy::too_many_arguments)]
    pub fn remember_with_expiry(
        &self,
        layer: MemoryLayer,
        scope: &str,
        key: &str,
        value: &str,
        status: KnowledgeStatus,
        confidence: f32,
        source: Option<&str>,
        provenance: &str,
        expires_ms: Option<u64>,
    ) -> Result<MemoryEntry> {
        let value = sanitize_for_storage(value)?;
        let key = sanitize_for_storage(key)?;
        let now = now_ms();
        // Find + insert + supersede run in one IMMEDIATE transaction:
        // previously each step took the store lock separately, so two
        // concurrent `remember`s for the same key could both observe "no
        // live entry" and both insert, leaving duplicate live rows.
        self.store.transact(|conn| {
            if let Some(existing) = find_memory_conn(conn, layer, scope, &key)? {
                // Conflict handling
                if confidence > existing.confidence + 0.05
                    || status_rank(status) > status_rank(existing.status)
                {
                    // New entry supersedes the old one. The id is generated
                    // *before* saving so the old row can point at it.
                    let new_id = gen_id("mem");
                    let prov = format!("{provenance} | supersedes {}", existing.id);
                    let entry = MemoryEntry {
                        id: new_id.clone(),
                        layer,
                        scope: scope.to_string(),
                        key,
                        value,
                        status,
                        confidence: confidence.max(existing.confidence),
                        source_experience: source
                            .map(|s| s.to_string())
                            .or_else(|| existing.source_experience.clone()),
                        provenance: prov,
                        created_ms: now,
                        updated_ms: now,
                        expires_ms,
                        superseded_by: None,
                    };
                    save_memory_conn(conn, &entry)?;
                    // Now retire the old entry, pointing at the new one.
                    // (Never at itself — `save_memory_conn` rejects self-loops.)
                    let mut old = existing.clone();
                    old.superseded_by = Some(new_id);
                    old.updated_ms = now;
                    save_memory_conn(conn, &old)?;
                    return Ok(entry);
                }
                // keep existing (superseded/expired rows are already
                // excluded by `find_memory_conn`), but a re-assertion is a
                // use: bump `updated_ms` so the curator can recover it from
                // `stale`/`archived` instead of aging it out.
                let mut kept = existing;
                mark_memory_used_conn(conn, &kept.id, now)?;
                kept.updated_ms = now;
                return Ok(kept);
            }
            let entry = MemoryEntry {
                id: gen_id("mem"),
                layer,
                scope: scope.to_string(),
                key,
                value,
                status,
                confidence,
                source_experience: source.map(|s| s.to_string()),
                provenance: provenance.to_string(),
                created_ms: now,
                updated_ms: now,
                expires_ms,
                superseded_by: None,
            };
            save_memory_conn(conn, &entry)?;
            Ok(entry)
        })
    }

    pub fn recall(
        &self,
        scope: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>> {
        let now = now_ms();
        // Store already filters superseded/expired in SQL; re-check here as
        // defence in depth so a future store change cannot leak dead rows.
        Ok(self
            .store
            .search_memory(scope, query, limit)?
            .into_iter()
            .filter(|m| m.is_live(now))
            .collect())
    }

    pub fn list(&self, scope: Option<&str>) -> Result<Vec<MemoryEntry>> {
        let now = now_ms();
        Ok(self
            .store
            .list_memory(scope)?
            .into_iter()
            .filter(|m| m.is_live(now))
            .collect())
    }

    /// Read any entry by id, including superseded/expired ones (audit).
    pub fn get_by_id(&self, id: &str) -> Result<Option<MemoryEntry>> {
        self.store.get_memory(id)
    }

    /// All entries including superseded/expired ones (audit/debug).
    pub fn list_all(&self, scope: Option<&str>) -> Result<Vec<MemoryEntry>> {
        self.store.list_memory_all(scope)
    }

    pub fn forget(&self, id: &str) -> Result<bool> {
        self.store.delete_memory(id)
    }

    /// Consolidation: find duplicate live keys across scopes? Here: merge
    /// entries with same (layer,scope,key) keeping highest confidence; the
    /// rest are superseded by the keeper (never by themselves).
    ///
    /// Operates on *all* rows so pre-existing duplicates that were never
    /// superseded are cleaned up too; already-superseded rows are left
    /// alone rather than re-pointed.
    pub fn consolidate(&self) -> Result<usize> {
        let all = self.store.list_memory_all(None)?;
        // group by (layer,scope,key)
        use std::collections::HashMap;
        let mut groups: HashMap<(String, String, String), Vec<MemoryEntry>> = HashMap::new();
        for m in all {
            groups
                .entry((m.layer.as_str().to_string(), m.scope.clone(), m.key.clone()))
                .or_default()
                .push(m);
        }
        let mut removed = 0usize;
        let now = now_ms();
        for (_k, mut v) in groups {
            if v.len() <= 1 {
                continue;
            }
            // keep highest confidence *live* entry: superseding rows onto an
            // already-dead keeper (superseded or expired) would hide the whole
            // group from recall. A group with no live entry is left alone.
            v.sort_by(|a, b| {
                b.confidence
                    .partial_cmp(&a.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let Some(keep) = v.iter().find(|m| m.is_live(now)).map(|m| m.id.clone()) else {
                continue;
            };
            for m in &v {
                if m.id == keep || m.is_superseded() {
                    continue;
                }
                // mark superseded (by the keeper, never by itself)
                if let Some(mut old) = self.store.get_memory(&m.id)? {
                    old.superseded_by = Some(keep.clone());
                    old.updated_ms = now;
                    self.store.save_memory(&old)?;
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    pub fn count(&self) -> Result<usize> {
        self.store.count_memory()
    }
}

fn status_rank(s: KnowledgeStatus) -> u8 {
    match s {
        KnowledgeStatus::Confirmed => 6,
        KnowledgeStatus::UserStated => 5,
        KnowledgeStatus::Observed => 4,
        KnowledgeStatus::Inferred => 3,
        KnowledgeStatus::Hypothesis => 2,
        KnowledgeStatus::Temporary => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_remembers_of_same_key_leave_one_live_entry() {
        let store = EvolutionStore::open_in_memory().unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for i in 0..8u32 {
            let store = store.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let memory = LayeredMemory::new(store);
                barrier.wait();
                memory
                    .remember(
                        MemoryLayer::Project,
                        "project:p1",
                        "db",
                        &format!("value-{i}"),
                        KnowledgeStatus::Observed,
                        0.5 + i as f32 * 0.1,
                        None,
                        "concurrency-test",
                    )
                    .unwrap()
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let all = store.list_memory_all(None).unwrap();
        let key_rows: Vec<&MemoryEntry> = all.iter().filter(|m| m.key == "db").collect();
        assert!(
            !key_rows.is_empty(),
            "at least one remember must have inserted"
        );
        let live = key_rows.iter().filter(|m| m.is_live(now_ms())).count();
        assert_eq!(
            live, 1,
            "find+insert+supersede is atomic: exactly one live entry per key"
        );
        // Every non-live row for the key must be properly superseded —
        // never a duplicate live row and never a self-loop.
        for row in &key_rows {
            if !row.is_live(now_ms()) {
                let by = row
                    .superseded_by
                    .as_deref()
                    .expect("dead row is superseded");
                assert_ne!(by, row.id.as_str(), "no self-supersession");
            }
        }
        assert!(
            store
                .find_memory(MemoryLayer::Project, "project:p1", "db")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn forget_deletes_a_live_entry_and_reports_unknown_ids() {
        let store = EvolutionStore::open_in_memory().unwrap();
        let memory = LayeredMemory::new(store);
        let entry = memory
            .remember(
                MemoryLayer::Project,
                "project:p1",
                "db",
                "postgres",
                KnowledgeStatus::Observed,
                0.6,
                None,
                "forget-test",
            )
            .unwrap();
        assert_eq!(memory.list(None).unwrap().len(), 1);

        assert!(memory.forget(&entry.id).unwrap());
        assert!(memory.list(None).unwrap().is_empty());
        assert!(memory.get_by_id(&entry.id).unwrap().is_none());
        assert!(!memory.forget(&entry.id).unwrap());
        assert!(!memory.forget("mem-unknown").unwrap());
    }

    fn seeded(
        id: &str,
        key: &str,
        confidence: f32,
        expires_ms: Option<u64>,
        superseded_by: Option<String>,
    ) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            layer: MemoryLayer::Semantic,
            scope: "project:p1".to_string(),
            key: key.to_string(),
            value: format!("v-{id}"),
            status: KnowledgeStatus::Observed,
            confidence,
            source_experience: None,
            provenance: "consolidate-test".to_string(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
            expires_ms,
            superseded_by,
        }
    }

    #[test]
    fn consolidate_keeps_a_live_entry_when_the_top_row_is_already_dead() {
        let store = EvolutionStore::open_in_memory().unwrap();
        let memory = LayeredMemory::new(store.clone());
        // Highest-confidence row in the group is already superseded: it must
        // not become the keeper, or every live row would point at a dead entry
        // and the whole group would vanish from recall.
        store
            .save_memory(&seeded(
                "dead-high",
                "db",
                0.99,
                None,
                Some("elsewhere".to_string()),
            ))
            .unwrap();
        store
            .save_memory(&seeded("live-mid", "db", 0.7, None, None))
            .unwrap();
        store
            .save_memory(&seeded("live-low", "db", 0.5, None, None))
            .unwrap();
        // Same hazard via expiry instead of supersession, in a second group.
        store
            .save_memory(&seeded(
                "expired-high",
                "cache",
                0.95,
                Some(now_ms() - 1),
                None,
            ))
            .unwrap();
        store
            .save_memory(&seeded("live-a", "cache", 0.6, None, None))
            .unwrap();
        store
            .save_memory(&seeded("live-b", "cache", 0.4, None, None))
            .unwrap();

        memory.consolidate().unwrap();

        let found_db = store
            .find_memory(MemoryLayer::Semantic, "project:p1", "db")
            .unwrap()
            .expect("a live entry must survive consolidation");
        assert_eq!(found_db.id, "live-mid");
        let low = store.get_memory("live-low").unwrap().unwrap();
        assert_eq!(low.superseded_by.as_deref(), Some("live-mid"));
        // The already-dead row keeps its original pointer; consolidation does
        // not re-point superseded rows.
        let dead = store.get_memory("dead-high").unwrap().unwrap();
        assert_eq!(dead.superseded_by.as_deref(), Some("elsewhere"));

        let found_cache = store
            .find_memory(MemoryLayer::Semantic, "project:p1", "cache")
            .unwrap()
            .expect("a live entry must survive consolidation");
        assert_eq!(found_cache.id, "live-a");
        let b = store.get_memory("live-b").unwrap().unwrap();
        assert_eq!(b.superseded_by.as_deref(), Some("live-a"));
    }

    #[test]
    fn consolidate_leaves_a_group_with_no_live_entry_alone() {
        let store = EvolutionStore::open_in_memory().unwrap();
        let memory = LayeredMemory::new(store.clone());
        store
            .save_memory(&seeded(
                "dead-1",
                "gone",
                0.9,
                None,
                Some("other".to_string()),
            ))
            .unwrap();
        store
            .save_memory(&seeded("dead-2", "gone", 0.5, Some(now_ms() - 1), None))
            .unwrap();

        let removed = memory.consolidate().unwrap();

        // No live keeper exists, so nothing is re-pointed: the expired row
        // stays expired (already invisible) rather than gaining a
        // superseded_by that names a dead entry.
        assert_eq!(removed, 0);
        let dead2 = store.get_memory("dead-2").unwrap().unwrap();
        assert!(dead2.superseded_by.is_none());
        assert!(
            store
                .find_memory(MemoryLayer::Semantic, "project:p1", "gone")
                .unwrap()
                .is_none(),
            "no live entry exists to find — and none was invented"
        );
    }
}
