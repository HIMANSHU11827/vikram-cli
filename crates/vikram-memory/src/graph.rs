//! Bi-Temporal Knowledge Graph backed by a dedicated OS SQLite WAL writer thread.
//!
//! Tokio worker threads never perform blocking SQLite operations; all reads and
//! writes flow through a bounded `mpsc::Sender<GraphCmd>` channel (capacity 256).

use crate::skill_compiler::MIN_RUNS_FOR_QUARANTINE;
use crate::{MemoryError, Result};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

pub const GRAPH_CHANNEL_CAPACITY: usize = 256;
pub const DEFAULT_ACT_R_DECAY: f64 = 0.5;

/// Compute ACT-R base-level activation score:
/// `ln(max(access_count, 1)) - max(decay_d, 0.0) * ln(max(age_secs, 1.0))`.
pub fn act_r_activation(access_count: u32, age_secs: f64, decay_d: f64) -> f64 {
    let freq = (access_count.max(1) as f64).ln();
    let decay = decay_d.max(0.0) * age_secs.max(1.0).ln();
    freq - decay
}

/// Rank `(KgFact, access_count)` pairs in descending order of ACT-R
/// base-level activation at `now_ms`, breaking ties by `confidence` desc and
/// `valid_from_ms` desc.
pub fn rank_by_act_r(items: Vec<(KgFact, u32)>, now_ms: u64, decay_d: f64) -> Vec<(KgFact, f64)> {
    let mut scored: Vec<(KgFact, f64)> = items
        .into_iter()
        .map(|(fact, access_count)| {
            let age_secs = now_ms.saturating_sub(fact.valid_from_ms) as f64 / 1000.0;
            let score = act_r_activation(access_count, age_secs, decay_d);
            (fact, score)
        })
        .collect();
    scored.sort_by(|(a_fact, a_score), (b_fact, b_score)| {
        b_score
            .total_cmp(a_score)
            .then_with(|| b_fact.confidence.total_cmp(&a_fact.confidence))
            .then_with(|| b_fact.valid_from_ms.cmp(&a_fact.valid_from_ms))
    });
    scored
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KgFact {
    pub id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub confidence: f64,
    pub valid_from_ms: u64,
    pub valid_to_ms: Option<u64>,
    pub tx_from_ms: u64,
    pub tx_to_ms: Option<u64>,
    pub source_uri: String,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
}

fn default_scope() -> String {
    "global".to_owned()
}

/// Summary of a `purge_expired` sweep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReport {
    /// Rows soft-tombstoned during this sweep (valid_to/tx_to set, history kept).
    pub tombstoned: usize,
    /// Rows hard-deleted during this sweep (row and FTS entry removed).
    pub purged: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillTelemetryRow {
    pub skill_name: String,
    pub successes: u64,
    pub failures: u64,
    pub quarantined: bool,
    pub updated_ms: u64,
}

enum DbTarget {
    File(PathBuf),
    Memory,
}

enum GraphCmd {
    AssertFact {
        subject: String,
        predicate: String,
        object: String,
        confidence: f64,
        valid_from_ms: u64,
        tx_from_ms: u64,
        source_uri: String,
        scope: String,
        expires_at_ms: Option<u64>,
        reply: oneshot::Sender<Result<KgFact>>,
    },
    ForgetFact {
        subject: String,
        predicate: String,
        object: Option<String>,
        as_of_ms: u64,
        scope: Option<String>,
        reply: oneshot::Sender<Result<usize>>,
    },
    QueryAt {
        query: String,
        as_of_valid_ms: u64,
        limit: usize,
        scopes: Vec<String>,
        reply: oneshot::Sender<Result<Vec<KgFact>>>,
    },
    AllHistory {
        subject: String,
        reply: oneshot::Sender<Result<Vec<KgFact>>>,
    },
    PurgeExpired {
        now_ms: u64,
        scope: Option<String>,
        hard_delete: bool,
        reply: oneshot::Sender<Result<PurgeReport>>,
    },
    GetDreamWatermark {
        session_id: String,
        reply: oneshot::Sender<Result<u64>>,
    },
    SetDreamWatermark {
        session_id: String,
        last_seq: u64,
        updated_ms: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    LastDreamRunMs {
        reply: oneshot::Sender<Result<Option<u64>>>,
    },
    RecordSkillTelemetry {
        skill_name: String,
        ok: bool,
        updated_ms: u64,
        reply: oneshot::Sender<Result<SkillTelemetryRow>>,
    },
    GetSkillTelemetry {
        skill_name: String,
        reply: oneshot::Sender<Result<Option<SkillTelemetryRow>>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Async handle to the Bi-Temporal Knowledge Graph actor.
#[derive(Clone, Debug)]
pub struct BiTemporalStore {
    tx: mpsc::Sender<GraphCmd>,
}

impl BiTemporalStore {
    /// Open (or create) a persistent WAL-backed Bi-Temporal Knowledge Graph at `path`.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::spawn_actor(DbTarget::File(path.as_ref().to_path_buf())).await
    }

    /// Open an ephemeral in-memory Bi-Temporal Knowledge Graph.
    pub async fn open_in_memory() -> Result<Self> {
        Self::spawn_actor(DbTarget::Memory).await
    }

    async fn spawn_actor(target: DbTarget) -> Result<Self> {
        let (tx, mut rx) = mpsc::channel::<GraphCmd>(GRAPH_CHANNEL_CAPACITY);
        let (init_tx, init_rx) = oneshot::channel::<Result<()>>();

        std::thread::Builder::new()
            .name("vikram-memory-graph".into())
            .spawn(move || {
                let mut conn = match open_and_migrate(target) {
                    Ok(conn) => {
                        let _ = init_tx.send(Ok(()));
                        conn
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                while let Some(cmd) = rx.blocking_recv() {
                    if let GraphCmd::Shutdown { reply } = cmd {
                        let _ = reply.send(());
                        break;
                    }
                    handle_command(&mut conn, cmd);
                }
            })?;

        init_rx.await.map_err(|_| MemoryError::StoreClosed)??;
        Ok(Self { tx })
    }

    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> GraphCmd,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .await
            .map_err(|_| MemoryError::StoreClosed)?;
        reply_rx.await.map_err(|_| MemoryError::StoreClosed)?
    }

    /// Assert a fact into the knowledge graph, automatically invalidating any
    /// prior active edge (`valid_to_ms IS NULL AND tx_to_ms IS NULL`) matching
    /// `(subject, predicate)` in the default `"global"` scope with no expiry.
    #[allow(clippy::too_many_arguments)]
    pub async fn assert_fact(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        confidence: f64,
        valid_from_ms: u64,
        tx_from_ms: u64,
        source_uri: &str,
    ) -> Result<KgFact> {
        self.assert_fact_scoped(
            subject,
            predicate,
            object,
            confidence,
            valid_from_ms,
            tx_from_ms,
            source_uri,
            "global",
            None,
        )
        .await
    }

    /// Assert a fact into `scope`, optionally with an expiry timestamp, invalidating
    /// prior active edges matching `(subject, predicate, scope)`.
    ///
    /// Rows of other scopes are never superseded, and already-expired rows are treated
    /// as inactive (so re-asserting the same edge inserts a fresh fact cleanly).
    #[allow(clippy::too_many_arguments)]
    pub async fn assert_fact_scoped(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        confidence: f64,
        valid_from_ms: u64,
        tx_from_ms: u64,
        source_uri: &str,
        scope: &str,
        expires_at_ms: Option<u64>,
    ) -> Result<KgFact> {
        if subject.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "fact subject must not be empty".to_owned(),
            ));
        }
        if predicate.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "fact predicate must not be empty".to_owned(),
            ));
        }
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(MemoryError::InvalidInput(format!(
                "fact confidence `{confidence}` must be finite and within [0.0, 1.0]"
            )));
        }
        let scope = scope.trim();
        if scope.is_empty() {
            return Err(MemoryError::InvalidInput(
                "fact scope must not be empty".to_owned(),
            ));
        }

        let subject = subject.to_owned();
        let predicate = predicate.to_owned();
        let object = object.to_owned();
        let source_uri = source_uri.to_owned();
        let scope = scope.to_owned();

        self.call(|reply| GraphCmd::AssertFact {
            subject,
            predicate,
            object,
            confidence,
            valid_from_ms,
            tx_from_ms,
            source_uri,
            scope,
            expires_at_ms,
            reply,
        })
        .await
    }

    /// Tombstone active edges matching `(subject, predicate)` (and `object` when given) by
    /// ending their validity and transaction time at `as_of_ms`, keeping history intact.
    pub async fn forget_fact(
        &self,
        subject: &str,
        predicate: &str,
        object: Option<&str>,
        as_of_ms: u64,
    ) -> Result<usize> {
        self.forget_fact_scoped(subject, predicate, object, as_of_ms, None)
            .await
    }

    /// Scoped variant of [`Self::forget_fact`]: when `scope` is `Some`, only active
    /// rows in that scope are tombstoned; `None` matches every scope.
    pub async fn forget_fact_scoped(
        &self,
        subject: &str,
        predicate: &str,
        object: Option<&str>,
        as_of_ms: u64,
        scope: Option<&str>,
    ) -> Result<usize> {
        if subject.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "fact subject must not be empty".to_owned(),
            ));
        }
        if predicate.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "fact predicate must not be empty".to_owned(),
            ));
        }
        if let Some(value) = object
            && value.trim().is_empty()
        {
            return Err(MemoryError::InvalidInput(
                "fact object must not be empty".to_owned(),
            ));
        }
        if let Some(value) = scope
            && value.trim().is_empty()
        {
            return Err(MemoryError::InvalidInput(
                "fact scope must not be empty".to_owned(),
            ));
        }
        let subject = subject.to_owned();
        let predicate = predicate.to_owned();
        let object = object.map(str::to_owned);
        let scope = scope.map(str::to_owned);
        self.call(|reply| GraphCmd::ForgetFact {
            subject,
            predicate,
            object,
            as_of_ms,
            scope,
            reply,
        })
        .await
    }

    /// Query facts valid at `as_of_valid_ms` using hybrid FTS5 + `LIKE` fallback.
    /// Matches every scope; expired facts are hidden.
    pub async fn query_at(
        &self,
        query: &str,
        as_of_valid_ms: u64,
        limit: usize,
    ) -> Result<Vec<KgFact>> {
        self.query_at_scoped(query, as_of_valid_ms, limit, &[])
            .await
    }

    /// Scoped variant of [`Self::query_at`]: when `scopes` is non-empty, only facts
    /// whose `scope` is in `scopes` are returned. Expired facts are always hidden.
    pub async fn query_at_scoped(
        &self,
        query: &str,
        as_of_valid_ms: u64,
        limit: usize,
        scopes: &[String],
    ) -> Result<Vec<KgFact>> {
        let query = query.to_owned();
        let scopes = scopes.to_vec();
        self.call(|reply| GraphCmd::QueryAt {
            query,
            as_of_valid_ms,
            limit,
            scopes,
            reply,
        })
        .await
    }

    /// Return full bi-temporal history for `subject`, including superseded edges.
    pub async fn all_history(&self, subject: &str) -> Result<Vec<KgFact>> {
        let subject = subject.to_owned();
        self.call(|reply| GraphCmd::AllHistory { subject, reply })
            .await
    }

    /// Sweep facts whose `expires_at_ms <= now_ms`, scoped to `scope` when given.
    ///
    /// Soft mode (`hard_delete = false`) tombstones active expired rows while retaining
    /// their audit history. Hard mode additionally deletes all expired tombstoned rows
    /// (and their FTS entries). Idempotent: a second sweep returns zero counts.
    pub async fn purge_expired(
        &self,
        now_ms: u64,
        scope: Option<&str>,
        hard_delete: bool,
    ) -> Result<PurgeReport> {
        if let Some(value) = scope
            && value.trim().is_empty()
        {
            return Err(MemoryError::InvalidInput(
                "fact scope must not be empty".to_owned(),
            ));
        }
        let scope = scope.map(str::to_owned);
        self.call(|reply| GraphCmd::PurgeExpired {
            now_ms,
            scope,
            hard_delete,
            reply,
        })
        .await
    }

    /// Return the last consolidated event sequence number for `session_id` (0 if none).
    pub async fn get_dream_watermark(&self, session_id: &str) -> Result<u64> {
        let session_id = session_id.to_owned();
        self.call(|reply| GraphCmd::GetDreamWatermark { session_id, reply })
            .await
    }

    /// Persist the last consolidated event sequence number for `session_id`.
    pub async fn set_dream_watermark(
        &self,
        session_id: &str,
        last_seq: u64,
        updated_ms: u64,
    ) -> Result<()> {
        if session_id.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "session_id must not be empty".to_owned(),
            ));
        }
        let session_id = session_id.to_owned();
        self.call(|reply| GraphCmd::SetDreamWatermark {
            session_id,
            last_seq,
            updated_ms,
            reply,
        })
        .await
    }

    /// Return the most recent consolidation timestamp across all sessions, if any.
    pub async fn last_dream_run_ms(&self) -> Result<Option<u64>> {
        self.call(|reply| GraphCmd::LastDreamRunMs { reply }).await
    }

    /// Record a skill invocation outcome durably and auto-quarantine when
    /// `failures > successes` after at least `MIN_RUNS_FOR_QUARANTINE` runs.
    pub async fn record_skill_telemetry(
        &self,
        skill_name: &str,
        ok: bool,
        updated_ms: u64,
    ) -> Result<SkillTelemetryRow> {
        if skill_name.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "skill_name must not be empty".to_owned(),
            ));
        }
        let skill_name = skill_name.to_owned();
        self.call(|reply| GraphCmd::RecordSkillTelemetry {
            skill_name,
            ok,
            updated_ms,
            reply,
        })
        .await
    }

    /// Fetch durable telemetry for `skill_name`, if recorded.
    pub async fn get_skill_telemetry(&self, skill_name: &str) -> Result<Option<SkillTelemetryRow>> {
        let skill_name = skill_name.to_owned();
        self.call(|reply| GraphCmd::GetSkillTelemetry { skill_name, reply })
            .await
    }

    /// Gracefully shut down the dedicated SQLite writer thread.
    pub async fn shutdown(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(GraphCmd::Shutdown { reply: reply_tx })
            .await
            .is_err()
        {
            return Ok(());
        }
        let _ = reply_rx.await;
        Ok(())
    }
}

fn open_and_migrate(target: DbTarget) -> Result<Connection> {
    let conn = match target {
        DbTarget::File(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            Connection::open(path)?
        }
        DbTarget::Memory => Connection::open_in_memory()?,
    };

    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS kg_facts (
            id TEXT PRIMARY KEY,
            subject TEXT NOT NULL,
            predicate TEXT NOT NULL,
            object TEXT NOT NULL,
            confidence REAL NOT NULL,
            valid_from_ms INTEGER NOT NULL,
            valid_to_ms INTEGER,
            tx_from_ms INTEGER NOT NULL,
            tx_to_ms INTEGER,
            source_uri TEXT NOT NULL,
            scope TEXT NOT NULL DEFAULT 'global',
            expires_at_ms INTEGER,
            access_count INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX IF NOT EXISTS idx_kg_facts_subject_pred
            ON kg_facts(subject, predicate, valid_to_ms, tx_to_ms);
        CREATE INDEX IF NOT EXISTS idx_kg_facts_valid_window
            ON kg_facts(valid_from_ms, valid_to_ms);

        CREATE VIRTUAL TABLE IF NOT EXISTS kg_facts_fts USING fts5(
            id UNINDEXED,
            subject,
            predicate,
            object
        );

        CREATE TABLE IF NOT EXISTS dream_watermarks (
            session_id TEXT PRIMARY KEY,
            last_seq INTEGER NOT NULL,
            updated_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS skill_telemetry (
            skill_name TEXT PRIMARY KEY,
            successes INTEGER NOT NULL,
            failures INTEGER NOT NULL,
            quarantined INTEGER NOT NULL,
            updated_ms INTEGER NOT NULL
        );
        "#,
    )?;

    // Idempotent column migration for databases created before memory scopes/TTL.
    if !column_exists(&conn, "kg_facts", "scope")? {
        conn.execute(
            "ALTER TABLE kg_facts ADD COLUMN scope TEXT NOT NULL DEFAULT 'global'",
            [],
        )?;
    }
    if !column_exists(&conn, "kg_facts", "expires_at_ms")? {
        conn.execute("ALTER TABLE kg_facts ADD COLUMN expires_at_ms INTEGER", [])?;
    }
    if !column_exists(&conn, "kg_facts", "access_count")? {
        conn.execute(
            "ALTER TABLE kg_facts ADD COLUMN access_count INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }

    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_kg_facts_scope_subject_pred
            ON kg_facts(scope, subject, predicate, valid_to_ms, tx_to_ms);
        CREATE INDEX IF NOT EXISTS idx_kg_facts_expires_at
            ON kg_facts(expires_at_ms);
        "#,
    )?;

    Ok(conn)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn handle_command(conn: &mut Connection, cmd: GraphCmd) {
    match cmd {
        GraphCmd::AssertFact {
            subject,
            predicate,
            object,
            confidence,
            valid_from_ms,
            tx_from_ms,
            source_uri,
            scope,
            expires_at_ms,
            reply,
        } => {
            let res = assert_fact_tx(
                conn,
                subject,
                predicate,
                object,
                confidence,
                valid_from_ms,
                tx_from_ms,
                source_uri,
                &scope,
                expires_at_ms,
            );
            let _ = reply.send(res);
        }
        GraphCmd::ForgetFact {
            subject,
            predicate,
            object,
            as_of_ms,
            scope,
            reply,
        } => {
            let res = forget_fact_tx(conn, subject, predicate, object, as_of_ms, scope.as_deref());
            let _ = reply.send(res);
        }
        GraphCmd::QueryAt {
            query,
            as_of_valid_ms,
            limit,
            scopes,
            reply,
        } => {
            let res = query_at_sync(conn, &query, as_of_valid_ms, limit, &scopes);
            let _ = reply.send(res);
        }
        GraphCmd::AllHistory { subject, reply } => {
            let res = all_history_sync(conn, &subject);
            let _ = reply.send(res);
        }
        GraphCmd::PurgeExpired {
            now_ms,
            scope,
            hard_delete,
            reply,
        } => {
            let res = purge_expired_tx(conn, now_ms, scope.as_deref(), hard_delete);
            let _ = reply.send(res);
        }
        GraphCmd::GetDreamWatermark { session_id, reply } => {
            let res = get_dream_watermark_sync(conn, &session_id);
            let _ = reply.send(res);
        }
        GraphCmd::SetDreamWatermark {
            session_id,
            last_seq,
            updated_ms,
            reply,
        } => {
            let res = set_dream_watermark_sync(conn, &session_id, last_seq, updated_ms);
            let _ = reply.send(res);
        }
        GraphCmd::LastDreamRunMs { reply } => {
            let res = last_dream_run_ms_sync(conn);
            let _ = reply.send(res);
        }
        GraphCmd::RecordSkillTelemetry {
            skill_name,
            ok,
            updated_ms,
            reply,
        } => {
            let res = record_skill_telemetry_tx(conn, &skill_name, ok, updated_ms);
            let _ = reply.send(res);
        }
        GraphCmd::GetSkillTelemetry { skill_name, reply } => {
            let res = get_skill_telemetry_sync(conn, &skill_name);
            let _ = reply.send(res);
        }
        GraphCmd::Shutdown { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn assert_fact_tx(
    conn: &mut Connection,
    subject: String,
    predicate: String,
    object: String,
    confidence: f64,
    valid_from_ms: u64,
    tx_from_ms: u64,
    source_uri: String,
    scope: &str,
    expires_at_ms: Option<u64>,
) -> Result<KgFact> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    // Only supersede active rows in the same scope that are not already expired at
    // the new fact's valid time; expired rows are treated as inactive.
    let superseded = tx.execute(
        "UPDATE kg_facts
         SET valid_to_ms = ?1, tx_to_ms = ?2
         WHERE subject = ?3 AND predicate = ?4
           AND scope = ?5
           AND valid_to_ms IS NULL AND tx_to_ms IS NULL
           AND (expires_at_ms IS NULL OR expires_at_ms > ?1)",
        params![
            valid_from_ms as i64,
            tx_from_ms as i64,
            subject,
            predicate,
            scope
        ],
    )?;

    if superseded > 0 {
        tracing::debug!(
            subject = %subject,
            predicate = %predicate,
            scope = %scope,
            superseded,
            valid_to_ms = valid_from_ms,
            "invalidated prior active knowledge graph edge(s)"
        );
    }

    let id = format!("fact-{}", Uuid::new_v4());
    let expires_param = expires_at_ms.map(|v| v as i64);
    tx.execute(
        "INSERT INTO kg_facts (
            id, subject, predicate, object, confidence,
            valid_from_ms, valid_to_ms, tx_from_ms, tx_to_ms, source_uri,
            scope, expires_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, NULL, ?8, ?9, ?10)",
        params![
            id,
            subject,
            predicate,
            object,
            confidence,
            valid_from_ms as i64,
            tx_from_ms as i64,
            source_uri,
            scope,
            expires_param,
        ],
    )?;

    tx.execute(
        "INSERT INTO kg_facts_fts (id, subject, predicate, object) VALUES (?1, ?2, ?3, ?4)",
        params![id, subject, predicate, object],
    )?;

    tx.commit()?;

    Ok(KgFact {
        id,
        subject,
        predicate,
        object,
        confidence,
        valid_from_ms,
        valid_to_ms: None,
        tx_from_ms,
        tx_to_ms: None,
        source_uri,
        scope: scope.to_owned(),
        expires_at_ms,
    })
}

fn forget_fact_tx(
    conn: &mut Connection,
    subject: String,
    predicate: String,
    object: Option<String>,
    as_of_ms: u64,
    scope: Option<&str>,
) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let invalidated = tx.execute(
        "UPDATE kg_facts
         SET valid_to_ms = MAX(valid_from_ms, ?1), tx_to_ms = ?2
         WHERE subject = ?3 AND predicate = ?4
           AND valid_to_ms IS NULL AND tx_to_ms IS NULL
           AND (?5 IS NULL OR object = ?5)
           AND (?6 IS NULL OR scope = ?6)",
        params![
            as_of_ms as i64,
            as_of_ms as i64,
            subject,
            predicate,
            object,
            scope
        ],
    )?;
    tx.commit()?;
    if invalidated > 0 {
        tracing::debug!(
            subject = %subject,
            predicate = %predicate,
            scope = ?scope,
            invalidated,
            as_of_ms,
            "tombstoned knowledge graph edge(s)"
        );
    }
    Ok(invalidated)
}

fn purge_expired_tx(
    conn: &mut Connection,
    now_ms: u64,
    scope: Option<&str>,
    hard_delete: bool,
) -> Result<PurgeReport> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now_i64 = now_ms as i64;

    let tombstoned = tx.execute(
        "UPDATE kg_facts
         SET valid_to_ms = MAX(valid_from_ms, expires_at_ms),
             tx_to_ms = ?1
         WHERE valid_to_ms IS NULL
           AND tx_to_ms IS NULL
           AND expires_at_ms IS NOT NULL
           AND expires_at_ms <= ?1
           AND (?2 IS NULL OR scope = ?2)",
        params![now_i64, scope],
    )?;

    let purged = if hard_delete {
        tx.execute(
            "DELETE FROM kg_facts_fts
             WHERE id IN (
                 SELECT id FROM kg_facts
                 WHERE expires_at_ms IS NOT NULL
                   AND expires_at_ms <= ?1
                   AND tx_to_ms IS NOT NULL
                   AND (?2 IS NULL OR scope = ?2)
             )",
            params![now_i64, scope],
        )?;
        tx.execute(
            "DELETE FROM kg_facts
             WHERE expires_at_ms IS NOT NULL
               AND expires_at_ms <= ?1
               AND tx_to_ms IS NOT NULL
               AND (?2 IS NULL OR scope = ?2)",
            params![now_i64, scope],
        )?
    } else {
        0
    };

    tx.commit()?;

    if tombstoned > 0 || purged > 0 {
        tracing::debug!(
            now_ms,
            scope = ?scope,
            hard_delete,
            tombstoned,
            purged,
            "purged expired knowledge graph fact(s)"
        );
    }

    Ok(PurgeReport { tombstoned, purged })
}

fn row_to_fact(row: &rusqlite::Row<'_>) -> rusqlite::Result<KgFact> {
    let valid_from = row.get::<_, i64>(5)?;
    let valid_to = row.get::<_, Option<i64>>(6)?;
    let tx_from = row.get::<_, i64>(7)?;
    let tx_to = row.get::<_, Option<i64>>(8)?;
    let expires_at = row.get::<_, Option<i64>>(11)?;

    Ok(KgFact {
        id: row.get(0)?,
        subject: row.get(1)?,
        predicate: row.get(2)?,
        object: row.get(3)?,
        confidence: row.get(4)?,
        valid_from_ms: valid_from.max(0) as u64,
        valid_to_ms: valid_to.map(|v| v.max(0) as u64),
        tx_from_ms: tx_from.max(0) as u64,
        tx_to_ms: tx_to.map(|v| v.max(0) as u64),
        source_uri: row.get(9)?,
        scope: row.get(10)?,
        expires_at_ms: expires_at.map(|v| v.max(0) as u64),
    })
}

fn escape_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '_'))
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect();

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

fn escape_like_pattern(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 4);
    escaped.push('%');
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped.push('%');
    escaped
}

fn scope_filter_clause(
    column: &str,
    scopes: &[String],
    first_param_index: usize,
) -> Option<String> {
    if scopes.is_empty() {
        return None;
    }
    let placeholders: Vec<String> = (0..scopes.len())
        .map(|i| format!("?{}", first_param_index + i))
        .collect();
    Some(format!("AND {column} IN ({})", placeholders.join(", ")))
}

fn record_fact_accesses(conn: &Connection, facts: &[KgFact]) -> Result<()> {
    if facts.is_empty() {
        return Ok(());
    }
    let mut stmt =
        conn.prepare_cached("UPDATE kg_facts SET access_count = access_count + 1 WHERE id = ?1")?;
    for fact in facts {
        stmt.execute(params![&fact.id])?;
    }
    Ok(())
}

fn query_at_sync(
    conn: &Connection,
    query: &str,
    as_of_valid_ms: u64,
    limit: usize,
    scopes: &[String],
) -> Result<Vec<KgFact>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let trimmed = query.trim();
    let as_of = as_of_valid_ms as i64;
    let candidate_limit_i64 = (limit.saturating_mul(4)).max(limit).min(500) as i64;

    if trimmed.is_empty() {
        let scope_clause = scope_filter_clause("scope", scopes, 3).unwrap_or_default();
        let sql = format!(
            "SELECT id, subject, predicate, object, confidence,
                    valid_from_ms, valid_to_ms, tx_from_ms, tx_to_ms, source_uri,
                    scope, expires_at_ms, access_count
             FROM kg_facts
             WHERE valid_from_ms <= ?1
               AND (valid_to_ms IS NULL OR valid_to_ms > ?1)
               AND (expires_at_ms IS NULL OR expires_at_ms > ?1)
               {scope_clause}
             ORDER BY valid_from_ms DESC, confidence DESC, rowid DESC
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut binds: Vec<SqlValue> = vec![
            SqlValue::Integer(as_of),
            SqlValue::Integer(candidate_limit_i64),
        ];
        binds.extend(scopes.iter().cloned().map(SqlValue::Text));
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let fact = row_to_fact(row)?;
            let access_count = row.get::<_, i64>(12)?.max(1) as u32;
            Ok((fact, access_count))
        })?;
        let candidates = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        let mut ranked: Vec<KgFact> =
            rank_by_act_r(candidates, as_of_valid_ms, DEFAULT_ACT_R_DECAY)
                .into_iter()
                .take(limit)
                .map(|(fact, _)| fact)
                .collect();
        ranked.truncate(limit);
        record_fact_accesses(conn, &ranked)?;
        return Ok(ranked);
    }

    let mut fts_scored: Vec<(KgFact, f64)> = Vec::new();
    let mut seen_ids = HashSet::new();

    if let Some(fts_query) = escape_fts5_query(trimmed) {
        let scope_clause = scope_filter_clause("f.scope", scopes, 4).unwrap_or_default();
        let sql = format!(
            "SELECT f.id, f.subject, f.predicate, f.object, f.confidence,
                    f.valid_from_ms, f.valid_to_ms, f.tx_from_ms, f.tx_to_ms, f.source_uri,
                    f.scope, f.expires_at_ms, f.access_count, bm25(kg_facts_fts)
             FROM kg_facts_fts fts
             JOIN kg_facts f ON f.id = fts.id
             WHERE kg_facts_fts MATCH ?1
               AND f.valid_from_ms <= ?2
               AND (f.valid_to_ms IS NULL OR f.valid_to_ms > ?2)
               AND (f.expires_at_ms IS NULL OR f.expires_at_ms > ?2)
               {scope_clause}
             ORDER BY bm25(kg_facts_fts) ASC, f.valid_from_ms DESC
             LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut binds: Vec<SqlValue> = vec![
            SqlValue::Text(fts_query),
            SqlValue::Integer(as_of),
            SqlValue::Integer(candidate_limit_i64),
        ];
        binds.extend(scopes.iter().cloned().map(SqlValue::Text));

        match stmt.query_map(params_from_iter(binds), |row| {
            let fact = row_to_fact(row)?;
            let access_count = row.get::<_, i64>(12)?.max(1) as u32;
            let bm25_raw = row.get::<_, f64>(13)?;
            Ok((fact, access_count, bm25_raw))
        }) {
            Ok(rows) => {
                for row in rows {
                    let (fact, access_count, bm25_raw) = row?;
                    if seen_ids.insert(fact.id.clone()) {
                        let age_secs =
                            as_of_valid_ms.saturating_sub(fact.valid_from_ms) as f64 / 1000.0;
                        let activation =
                            act_r_activation(access_count, age_secs, DEFAULT_ACT_R_DECAY);
                        // SQLite bm25() is negative for better matches; negate so higher is better.
                        let combined_score = (-bm25_raw) + activation;
                        fts_scored.push((fact, combined_score));
                    }
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "FTS5 match failed; falling back to LIKE query");
            }
        }
    }

    fts_scored.sort_by(|(a_fact, a_score), (b_fact, b_score)| {
        b_score
            .total_cmp(a_score)
            .then_with(|| b_fact.confidence.total_cmp(&a_fact.confidence))
            .then_with(|| b_fact.valid_from_ms.cmp(&a_fact.valid_from_ms))
    });

    let mut results: Vec<KgFact> = fts_scored
        .into_iter()
        .take(limit)
        .map(|(fact, _)| fact)
        .collect();

    if results.len() < limit {
        let like_pattern = escape_like_pattern(trimmed);
        let scope_clause = scope_filter_clause("scope", scopes, 4).unwrap_or_default();
        let sql = format!(
            "SELECT id, subject, predicate, object, confidence,
                    valid_from_ms, valid_to_ms, tx_from_ms, tx_to_ms, source_uri,
                    scope, expires_at_ms, access_count
             FROM kg_facts
             WHERE valid_from_ms <= ?2
               AND (valid_to_ms IS NULL OR valid_to_ms > ?2)
               AND (expires_at_ms IS NULL OR expires_at_ms > ?2)
               AND (
                   subject LIKE ?1 ESCAPE '\\'
                   OR predicate LIKE ?1 ESCAPE '\\'
                   OR object LIKE ?1 ESCAPE '\\'
               )
               {scope_clause}
             ORDER BY valid_from_ms DESC, confidence DESC, rowid DESC
             LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut binds: Vec<SqlValue> = vec![
            SqlValue::Text(like_pattern),
            SqlValue::Integer(as_of),
            SqlValue::Integer(candidate_limit_i64),
        ];
        binds.extend(scopes.iter().cloned().map(SqlValue::Text));
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let fact = row_to_fact(row)?;
            let access_count = row.get::<_, i64>(12)?.max(1) as u32;
            Ok((fact, access_count))
        })?;
        let mut like_candidates = Vec::new();
        for row in rows {
            let (fact, access_count) = row?;
            if seen_ids.insert(fact.id.clone()) {
                like_candidates.push((fact, access_count));
            }
        }
        let needed = limit - results.len();
        for (fact, _) in rank_by_act_r(like_candidates, as_of_valid_ms, DEFAULT_ACT_R_DECAY)
            .into_iter()
            .take(needed)
        {
            results.push(fact);
        }
    }

    record_fact_accesses(conn, &results)?;
    Ok(results)
}

fn all_history_sync(conn: &Connection, subject: &str) -> Result<Vec<KgFact>> {
    let mut stmt = conn.prepare(
        "SELECT id, subject, predicate, object, confidence,
                valid_from_ms, valid_to_ms, tx_from_ms, tx_to_ms, source_uri,
                scope, expires_at_ms
         FROM kg_facts
         WHERE subject = ?1
         ORDER BY valid_from_ms ASC, tx_from_ms ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(params![subject], row_to_fact)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(MemoryError::from)
}

fn get_dream_watermark_sync(conn: &Connection, session_id: &str) -> Result<u64> {
    let seq = conn
        .query_row(
            "SELECT last_seq FROM dream_watermarks WHERE session_id = ?1",
            params![session_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(seq.map(|v| v.max(0) as u64).unwrap_or(0))
}

fn set_dream_watermark_sync(
    conn: &Connection,
    session_id: &str,
    last_seq: u64,
    updated_ms: u64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO dream_watermarks (session_id, last_seq, updated_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO UPDATE SET
             last_seq = excluded.last_seq,
             updated_ms = excluded.updated_ms",
        params![session_id, last_seq as i64, updated_ms as i64],
    )?;
    Ok(())
}

fn last_dream_run_ms_sync(conn: &Connection) -> Result<Option<u64>> {
    let ts = conn.query_row("SELECT MAX(updated_ms) FROM dream_watermarks", [], |row| {
        row.get::<_, Option<i64>>(0)
    })?;
    Ok(ts.map(|v| v.max(0) as u64))
}

fn record_skill_telemetry_tx(
    conn: &mut Connection,
    skill_name: &str,
    ok: bool,
    updated_ms: u64,
) -> Result<SkillTelemetryRow> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = tx
        .query_row(
            "SELECT successes, failures, quarantined
             FROM skill_telemetry
             WHERE skill_name = ?1",
            params![skill_name],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;

    let (prev_succ, prev_fail, prev_quarantined) = match existing {
        Some((s, f, q)) => (s.max(0) as u64, f.max(0) as u64, q != 0),
        None => (0, 0, false),
    };

    let successes = prev_succ.saturating_add(u64::from(ok));
    let failures = prev_fail.saturating_add(u64::from(!ok));
    let total = successes.saturating_add(failures);
    let quarantined =
        prev_quarantined || (total >= MIN_RUNS_FOR_QUARANTINE as u64 && failures > successes);

    tx.execute(
        "INSERT INTO skill_telemetry (skill_name, successes, failures, quarantined, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(skill_name) DO UPDATE SET
             successes = excluded.successes,
             failures = excluded.failures,
             quarantined = excluded.quarantined,
             updated_ms = excluded.updated_ms",
        params![
            skill_name,
            successes as i64,
            failures as i64,
            i64::from(quarantined),
            updated_ms as i64,
        ],
    )?;

    tx.commit()?;

    Ok(SkillTelemetryRow {
        skill_name: skill_name.to_owned(),
        successes,
        failures,
        quarantined,
        updated_ms,
    })
}

fn get_skill_telemetry_sync(
    conn: &Connection,
    skill_name: &str,
) -> Result<Option<SkillTelemetryRow>> {
    conn.query_row(
        "SELECT skill_name, successes, failures, quarantined, updated_ms
         FROM skill_telemetry
         WHERE skill_name = ?1",
        params![skill_name],
        |row| {
            let successes = row.get::<_, i64>(1)?.max(0) as u64;
            let failures = row.get::<_, i64>(2)?.max(0) as u64;
            let quarantined = row.get::<_, i64>(3)? != 0;
            let updated_ms = row.get::<_, i64>(4)?.max(0) as u64;
            Ok(SkillTelemetryRow {
                skill_name: row.get(0)?,
                successes,
                failures,
                quarantined,
                updated_ms,
            })
        },
    )
    .optional()
    .map_err(MemoryError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bi_temporal_point_in_time_query_and_history() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();

        let fact_a = store
            .assert_fact(
                "user:himanshu",
                "preferred_editor",
                "neovim",
                0.95,
                100,
                100,
                "kernel://session/s1/seq/1",
            )
            .await
            .unwrap();
        assert_eq!(fact_a.valid_to_ms, None);
        assert_eq!(fact_a.tx_to_ms, None);

        let fact_b = store
            .assert_fact(
                "user:himanshu",
                "preferred_editor",
                "helix",
                0.99,
                200,
                200,
                "kernel://session/s1/seq/2",
            )
            .await
            .unwrap();
        assert_eq!(fact_b.valid_to_ms, None);

        let at_150 = store.query_at("preferred_editor", 150, 10).await.unwrap();
        assert_eq!(at_150.len(), 1);
        assert_eq!(at_150[0].id, fact_a.id);
        assert_eq!(at_150[0].object, "neovim");
        assert_eq!(at_150[0].valid_to_ms, Some(200));

        let at_250 = store.query_at("preferred_editor", 250, 10).await.unwrap();
        assert_eq!(at_250.len(), 1);
        assert_eq!(at_250[0].id, fact_b.id);
        assert_eq!(at_250[0].object, "helix");
        assert_eq!(at_250[0].valid_to_ms, None);

        // Before valid_from returns nothing
        let at_50 = store.query_at("preferred_editor", 50, 10).await.unwrap();
        assert!(at_50.is_empty());

        // Special characters and LIKE fallback work cleanly without FTS5 syntax errors
        let like_fallback = store.query_at("eovi", 150, 10).await.unwrap();
        assert_eq!(like_fallback.len(), 1);
        assert_eq!(like_fallback[0].id, fact_a.id);

        let special_query = store
            .query_at("\"user:himanshu\" (OR)", 250, 10)
            .await
            .unwrap();
        assert_eq!(special_query.len(), 1);
        assert_eq!(special_query[0].id, fact_b.id);

        let history = store.all_history("user:himanshu").await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id, fact_a.id);
        assert_eq!(history[0].valid_to_ms, Some(200));
        assert_eq!(history[0].tx_to_ms, Some(200));
        assert_eq!(history[1].id, fact_b.id);
        assert_eq!(history[1].valid_to_ms, None);
        assert_eq!(history[1].tx_to_ms, None);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dream_watermarks_and_skill_telemetry_persist_across_reopen() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("kg.db");

        {
            let store = BiTemporalStore::open(&db_path).await.unwrap();
            assert_eq!(store.get_dream_watermark("ses-1").await.unwrap(), 0);
            store.set_dream_watermark("ses-1", 42, 1_000).await.unwrap();
            assert_eq!(store.get_dream_watermark("ses-1").await.unwrap(), 42);
            store.set_dream_watermark("ses-1", 84, 2_000).await.unwrap();
            assert_eq!(store.get_dream_watermark("ses-1").await.unwrap(), 84);

            assert_eq!(store.get_skill_telemetry("s1").await.unwrap(), None);
            let r1 = store.record_skill_telemetry("s1", false, 10).await.unwrap();
            assert_eq!(r1.failures, 1);
            assert!(!r1.quarantined);
            let _ = store.record_skill_telemetry("s1", false, 20).await.unwrap();
            let _ = store.record_skill_telemetry("s1", false, 30).await.unwrap();
            let r4 = store.record_skill_telemetry("s1", false, 40).await.unwrap();
            assert_eq!(r4.successes, 0);
            assert_eq!(r4.failures, 4);
            assert!(r4.quarantined);

            store.shutdown().await.unwrap();
        }

        let reopened = BiTemporalStore::open(&db_path).await.unwrap();
        assert_eq!(reopened.get_dream_watermark("ses-1").await.unwrap(), 84);
        let row = reopened.get_skill_telemetry("s1").await.unwrap().unwrap();
        assert_eq!(row.successes, 0);
        assert_eq!(row.failures, 4);
        assert!(row.quarantined);
        assert_eq!(row.updated_ms, 40);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn forget_fact_tombstones_current_edges_and_keeps_history() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();
        store
            .assert_fact("user", "editor", "neovim", 0.9, 100, 100, "test")
            .await
            .unwrap();
        store
            .assert_fact("user", "editor", "helix", 0.9, 200, 200, "test")
            .await
            .unwrap();

        assert_eq!(
            store
                .forget_fact("user", "editor", Some("wrong"), 300)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .forget_fact("user", "editor", None, 300)
                .await
                .unwrap(),
            1
        );
        assert!(store.query_at("editor", 350, 10).await.unwrap().is_empty());
        assert!(store.query_at("neovim", 350, 10).await.unwrap().is_empty());
        let historical = store.query_at("editor", 250, 10).await.unwrap();
        assert_eq!(historical.len(), 1);
        assert_eq!(historical[0].object, "helix");
        let history = store.all_history("user").await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().any(|fact| fact.object == "helix"
            && fact.valid_to_ms == Some(300)
            && fact.tx_to_ms == Some(300)));
        assert_eq!(
            store
                .forget_fact("user", "editor", None, 400)
                .await
                .unwrap(),
            0
        );

        store
            .assert_fact("user", "editor", "vim", 0.9, 500, 500, "test")
            .await
            .unwrap();
        let current = store.query_at("editor", 600, 10).await.unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].object, "vim");
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn query_at_prefers_recent_facts_over_stale_high_confidence() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();
        let as_of = 60 * 24 * 60 * 60 * 1_000u64;
        store
            .assert_fact("user", "old_pref", "stale", 0.95, 0, 0, "test")
            .await
            .unwrap();
        store
            .assert_fact("user", "new_pref", "fresh", 0.6, as_of, as_of, "test")
            .await
            .unwrap();

        let ranked = store.query_at("", as_of + 1, 10).await.unwrap();
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].object, "fresh");
        assert_eq!(ranked[1].object, "stale");
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn scoped_asserts_supersede_only_same_scope_and_queries_filter_scopes() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();

        let global_fact = store
            .assert_fact_scoped(
                "user", "editor", "neovim", 0.9, 100, 100, "test", "global", None,
            )
            .await
            .unwrap();
        assert_eq!(global_fact.scope, "global");
        assert_eq!(global_fact.expires_at_ms, None);

        let _scope_x = store
            .assert_fact_scoped(
                "user",
                "editor",
                "helix",
                0.9,
                200,
                200,
                "test",
                "project:x",
                None,
            )
            .await
            .unwrap();
        let scope_y = store
            .assert_fact_scoped(
                "user",
                "editor",
                "emacs",
                0.9,
                300,
                300,
                "test",
                "project:y",
                None,
            )
            .await
            .unwrap();
        assert_eq!(scope_y.scope, "project:y");

        // Default query spans every scope; cross-scope rows are not superseded.
        assert_eq!(store.query_at("editor", 400, 10).await.unwrap().len(), 3);
        assert_eq!(store.query_at("", 400, 10).await.unwrap().len(), 3);

        // Scope filter applies in the FTS path.
        let x_only = store
            .query_at_scoped("editor", 400, 10, &["project:x".to_owned()])
            .await
            .unwrap();
        assert_eq!(x_only.len(), 1);
        assert_eq!(x_only[0].object, "helix");

        // ...and in the LIKE fallback path (token is not a full FTS match).
        let y_like = store
            .query_at_scoped("emac", 400, 10, &["project:y".to_owned()])
            .await
            .unwrap();
        assert_eq!(y_like.len(), 1);
        assert_eq!(y_like[0].object, "emacs");

        // ...and in the empty-query path.
        let multi = store
            .query_at_scoped("", 400, 10, &["global".to_owned(), "project:y".to_owned()])
            .await
            .unwrap();
        assert_eq!(multi.len(), 2);
        assert!(multi.iter().any(|f| f.object == "neovim"));
        assert!(multi.iter().any(|f| f.object == "emacs"));
        assert!(
            store
                .query_at_scoped("", 400, 10, &["missing".to_owned()])
                .await
                .unwrap()
                .is_empty()
        );

        // Re-asserting the same (subject, predicate, scope) supersedes only that scope.
        let updated_x = store
            .assert_fact_scoped(
                "user",
                "editor",
                "kakoune",
                0.95,
                400,
                400,
                "test",
                "project:x",
                None,
            )
            .await
            .unwrap();
        let x_only_again = store
            .query_at_scoped("editor", 450, 10, &["project:x".to_owned()])
            .await
            .unwrap();
        assert_eq!(x_only_again.len(), 1);
        assert_eq!(x_only_again[0].id, updated_x.id);

        let full_history = store.all_history("user").await.unwrap();
        let x_history: Vec<&KgFact> = full_history
            .iter()
            .filter(|f| f.scope == "project:x")
            .collect();
        assert_eq!(x_history.len(), 2);
        assert_eq!(x_history[0].object, "helix");
        assert_eq!(x_history[0].valid_to_ms, Some(400));
        assert_eq!(x_history[1].object, "kakoune");
        assert_eq!(x_history[1].valid_to_ms, None);

        let global_history: Vec<&KgFact> = full_history
            .iter()
            .filter(|f| f.scope == "global")
            .collect();
        assert_eq!(global_history.len(), 1);
        assert_eq!(global_history[0].valid_to_ms, None);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn query_at_hides_expired_facts_and_reassert_treats_expired_as_inactive() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();

        let expiring = store
            .assert_fact_scoped(
                "svc",
                "token",
                "abc",
                0.9,
                100,
                100,
                "test",
                "session:s1",
                Some(500),
            )
            .await
            .unwrap();
        assert_eq!(expiring.expires_at_ms, Some(500));
        assert_eq!(expiring.scope, "session:s1");

        // Visible before expiry in every query path.
        assert_eq!(store.query_at("token", 400, 10).await.unwrap().len(), 1);
        assert_eq!(store.query_at("toke", 400, 10).await.unwrap().len(), 1);
        assert_eq!(store.query_at("", 400, 10).await.unwrap().len(), 1);

        // Hidden at and after expiry in every query path.
        assert!(store.query_at("token", 500, 10).await.unwrap().is_empty());
        assert!(store.query_at("toke", 500, 10).await.unwrap().is_empty());
        assert!(store.query_at("", 500, 10).await.unwrap().is_empty());
        assert!(
            store
                .query_at_scoped("token", 500, 10, &["session:s1".to_owned()])
                .await
                .unwrap()
                .is_empty()
        );

        // Re-asserting after expiry inserts a fresh fact without superseding the expired row.
        let fresh = store
            .assert_fact_scoped(
                "svc",
                "token",
                "xyz",
                0.95,
                600,
                600,
                "test",
                "session:s1",
                None,
            )
            .await
            .unwrap();
        let history = store.all_history("svc").await.unwrap();
        assert_eq!(history.len(), 2);
        let old = history.iter().find(|f| f.id == expiring.id).unwrap();
        assert_eq!(old.valid_to_ms, None);
        assert_eq!(old.tx_to_ms, None);
        assert_eq!(old.expires_at_ms, Some(500));
        let new = history.iter().find(|f| f.id == fresh.id).unwrap();
        assert_eq!(new.valid_to_ms, None);
        let current = store.query_at("token", 700, 10).await.unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, fresh.id);

        // Legacy assert_fact keeps global scope and no expiry.
        let legacy = store
            .assert_fact("svc", "legacy_pred", "old", 0.9, 100, 100, "test")
            .await
            .unwrap();
        assert_eq!(legacy.scope, "global");
        assert_eq!(legacy.expires_at_ms, None);
        let legacy_hits = store
            .query_at_scoped("legacy_pred", 10_000, 10, &["global".to_owned()])
            .await
            .unwrap();
        assert_eq!(legacy_hits.len(), 1);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn forget_fact_scoped_only_tombstones_matching_scope() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();
        let global = store
            .assert_fact_scoped(
                "user",
                "pref",
                "global_val",
                0.9,
                100,
                100,
                "test",
                "global",
                None,
            )
            .await
            .unwrap();
        let scoped = store
            .assert_fact_scoped(
                "user",
                "pref",
                "scoped_val",
                0.9,
                100,
                100,
                "test",
                "scope:b",
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            store
                .forget_fact_scoped("user", "pref", None, 300, Some("scope:a"))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .forget_fact_scoped("user", "pref", None, 300, Some("scope:b"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .forget_fact_scoped("user", "pref", None, 300, Some("scope:b"))
                .await
                .unwrap(),
            0
        );

        let history = store.all_history("user").await.unwrap();
        let scoped_row = history.iter().find(|f| f.id == scoped.id).unwrap();
        assert_eq!(scoped_row.valid_to_ms, Some(300));
        assert_eq!(scoped_row.tx_to_ms, Some(300));
        let global_row = history.iter().find(|f| f.id == global.id).unwrap();
        assert_eq!(global_row.valid_to_ms, None);
        assert_eq!(global_row.tx_to_ms, None);

        // Unscoped legacy forget still tombstones remaining active rows.
        assert_eq!(
            store.forget_fact("user", "pref", None, 400).await.unwrap(),
            1
        );
        assert!(store.query_at("pref", 500, 10).await.unwrap().is_empty());

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn purge_expired_soft_then_hard_is_idempotent_and_cleans_fts() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("kg.db");
        let store = BiTemporalStore::open(&db_path).await.unwrap();

        let expired_scoped = store
            .assert_fact_scoped(
                "svc",
                "secret_a",
                "alpha",
                0.9,
                100,
                100,
                "test",
                "session:s1",
                Some(350),
            )
            .await
            .unwrap();
        let expired_global = store
            .assert_fact_scoped(
                "svc",
                "secret_b",
                "beta",
                0.9,
                100,
                100,
                "test",
                "global",
                Some(300),
            )
            .await
            .unwrap();
        let live_scoped = store
            .assert_fact_scoped(
                "svc",
                "live_c",
                "gamma",
                0.9,
                100,
                100,
                "test",
                "session:s1",
                Some(5_000),
            )
            .await
            .unwrap();
        let eternal = store
            .assert_fact_scoped(
                "svc", "keep_d", "delta", 0.9, 100, 100, "test", "global", None,
            )
            .await
            .unwrap();

        // Soft sweep scoped to session:s1 at now=400: only alpha is tombstoned.
        let r1 = store
            .purge_expired(400, Some("session:s1"), false)
            .await
            .unwrap();
        assert_eq!(
            r1,
            PurgeReport {
                tombstoned: 1,
                purged: 0
            }
        );
        let history = store.all_history("svc").await.unwrap();
        let alpha = history.iter().find(|f| f.id == expired_scoped.id).unwrap();
        assert_eq!(alpha.valid_to_ms, Some(350));
        assert_eq!(alpha.tx_to_ms, Some(400));
        let beta = history.iter().find(|f| f.id == expired_global.id).unwrap();
        assert_eq!(beta.valid_to_ms, None);
        assert_eq!(beta.tx_to_ms, None);

        // Repeating the same sweep is a no-op.
        assert_eq!(
            store
                .purge_expired(400, Some("session:s1"), false)
                .await
                .unwrap(),
            PurgeReport::default()
        );

        // Global soft sweep tombstones beta only.
        let r2 = store.purge_expired(400, None, false).await.unwrap();
        assert_eq!(
            r2,
            PurgeReport {
                tombstoned: 1,
                purged: 0
            }
        );
        assert_eq!(
            store.purge_expired(400, None, false).await.unwrap(),
            PurgeReport::default()
        );

        // Live gamma and non-expiring delta remain active.
        let active = store.query_at_scoped("", 400, 10, &[]).await.unwrap();
        assert_eq!(active.len(), 2);
        assert!(active.iter().any(|f| f.id == live_scoped.id));
        assert!(active.iter().any(|f| f.id == eternal.id));

        // Hard sweep at 6000: gamma expires at 5000 (tombstoned), all three tombstones purged.
        let r3 = store.purge_expired(6_000, None, true).await.unwrap();
        assert_eq!(
            r3,
            PurgeReport {
                tombstoned: 1,
                purged: 3
            }
        );
        assert_eq!(
            store.purge_expired(6_000, None, true).await.unwrap(),
            PurgeReport::default()
        );

        // Only the non-expiring fact survives in history and queries.
        let remaining = store.all_history("svc").await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, eternal.id);
        let after = store.query_at("", 10_000, 10).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, eternal.id);

        // Hard purge left no FTS/LIKE ghost matches for deleted terms.
        assert!(store.query_at("alpha", 200, 10).await.unwrap().is_empty());
        assert!(store.query_at("beta", 200, 10).await.unwrap().is_empty());
        assert!(store.query_at("gamma", 200, 10).await.unwrap().is_empty());

        store.shutdown().await.unwrap();

        // Inspect the database directly: FTS holds exactly the one surviving fact.
        let conn = Connection::open(&db_path).unwrap();
        let fts_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM kg_facts_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_count, 1);
        let expired_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM kg_facts WHERE expires_at_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(expired_rows, 0);
    }

    #[tokio::test]
    async fn open_migrates_legacy_kg_facts_schema_idempotently() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("legacy.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE kg_facts (
                    id TEXT PRIMARY KEY,
                    subject TEXT NOT NULL,
                    predicate TEXT NOT NULL,
                    object TEXT NOT NULL,
                    confidence REAL NOT NULL,
                    valid_from_ms INTEGER NOT NULL,
                    valid_to_ms INTEGER,
                    tx_from_ms INTEGER NOT NULL,
                    tx_to_ms INTEGER,
                    source_uri TEXT NOT NULL
                );
                CREATE VIRTUAL TABLE kg_facts_fts USING fts5(
                    id UNINDEXED,
                    subject,
                    predicate,
                    object
                );
                "#,
            )
            .unwrap();
            conn.execute(
                "INSERT INTO kg_facts (
                    id, subject, predicate, object, confidence,
                    valid_from_ms, valid_to_ms, tx_from_ms, tx_to_ms, source_uri
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, NULL, ?8)",
                params![
                    "legacy-1",
                    "legacy_user",
                    "legacy_pref",
                    "legacy_obj",
                    0.9,
                    100i64,
                    100i64,
                    "legacy-source"
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO kg_facts_fts (id, subject, predicate, object) VALUES (?1, ?2, ?3, ?4)",
                params!["legacy-1", "legacy_user", "legacy_pref", "legacy_obj"],
            )
            .unwrap();
        }

        let store = BiTemporalStore::open(&db_path).await.unwrap();
        let hits = store.query_at("legacy_pref", 500, 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "legacy-1");
        assert_eq!(hits[0].scope, "global");
        assert_eq!(hits[0].expires_at_ms, None);

        let history = store.all_history("legacy_user").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].scope, "global");
        assert_eq!(history[0].expires_at_ms, None);
        assert_eq!(
            store
                .forget_fact("legacy_user", "legacy_pref", None, 600)
                .await
                .unwrap(),
            1
        );
        store.shutdown().await.unwrap();

        let conn = Connection::open(&db_path).unwrap();
        assert!(column_exists(&conn, "kg_facts", "scope").unwrap());
        assert!(column_exists(&conn, "kg_facts", "expires_at_ms").unwrap());
        drop(conn);

        // Re-opening runs the migration checks again without error.
        let reopened = BiTemporalStore::open(&db_path).await.unwrap();
        let history = reopened.all_history("legacy_user").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].scope, "global");
        assert_eq!(history[0].valid_to_ms, Some(600));
        reopened.shutdown().await.unwrap();
    }

    #[test]
    fn act_r_activation_and_rank_prefer_higher_frequency_and_fresher_facts() {
        // Higher access count yields higher activation at the same age.
        let low_freq = act_r_activation(1, 60.0, DEFAULT_ACT_R_DECAY);
        let high_freq = act_r_activation(10, 60.0, DEFAULT_ACT_R_DECAY);
        assert!(high_freq > low_freq);

        // Fresher timestamp (smaller age) yields higher activation at the same access count.
        let stale = act_r_activation(3, 86_400.0, DEFAULT_ACT_R_DECAY);
        let fresh = act_r_activation(3, 5.0, DEFAULT_ACT_R_DECAY);
        assert!(fresh > stale);

        let now_ms = 1_000_000;
        let make_fact = |id: &str, valid_from_ms: u64, confidence: f64| KgFact {
            id: id.to_owned(),
            subject: "user".to_owned(),
            predicate: "prefers".to_owned(),
            object: id.to_owned(),
            confidence,
            valid_from_ms,
            valid_to_ms: None,
            tx_from_ms: valid_from_ms,
            tx_to_ms: None,
            source_uri: "test".to_owned(),
            scope: "global".to_owned(),
            expires_at_ms: None,
        };

        let stale_low = make_fact("stale-low", now_ms - 600_000, 0.9);
        let fresh_low = make_fact("fresh-low", now_ms - 5_000, 0.9);
        let fresh_high = make_fact("fresh-high", now_ms - 5_000, 0.9);

        let ranked = rank_by_act_r(
            vec![(stale_low, 1), (fresh_low, 1), (fresh_high, 8)],
            now_ms,
            DEFAULT_ACT_R_DECAY,
        );
        let ids: Vec<&str> = ranked.iter().map(|(f, _)| f.id.as_str()).collect();
        assert_eq!(ids, vec!["fresh-high", "fresh-low", "stale-low"]);
        assert!(ranked[0].1 > ranked[1].1);
        assert!(ranked[1].1 > ranked[2].1);
    }

    #[tokio::test]
    async fn query_at_ranks_with_live_act_r_and_bm25_and_updates_access_count() {
        let store = BiTemporalStore::open_in_memory().await.unwrap();

        // Insert a fact that gets accessed repeatedly so its ACT-R frequency term rises.
        let boosted = store
            .assert_fact(
                "user",
                "compiler_flag",
                "rust_target_native_alpha",
                0.85,
                1_000,
                1_000,
                "test",
            )
            .await
            .unwrap();

        // Query it several times to boost its access_count before inserting a newer sibling.
        for _ in 0..5 {
            let hits = store
                .query_at("rust_target_native_alpha", 2_000, 10)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, boosted.id);
        }

        // Insert a slightly newer fact with the same query token and higher confidence,
        // but only 1 access. At t = 2_500 both are very recent, so ACT-R frequency
        // (`ln(6)` vs `ln(1)`) lets `boosted` outrank `unaccessed` in FTS5 + empty queries.
        let unaccessed = store
            .assert_fact(
                "user",
                "linker_flag",
                "rust_target_native_beta",
                0.95,
                2_000,
                2_000,
                "test",
            )
            .await
            .unwrap();

        let fts_ranked = store
            .query_at("rust_target_native", 2_500, 10)
            .await
            .unwrap();
        assert_eq!(fts_ranked.len(), 2);
        assert_eq!(fts_ranked[0].id, boosted.id);
        assert_eq!(fts_ranked[1].id, unaccessed.id);

        let empty_ranked = store.query_at("", 2_500, 10).await.unwrap();
        assert_eq!(empty_ranked.len(), 2);
        assert_eq!(empty_ranked[0].id, boosted.id);
        assert_eq!(empty_ranked[1].id, unaccessed.id);

        store.shutdown().await.unwrap();
    }
}
