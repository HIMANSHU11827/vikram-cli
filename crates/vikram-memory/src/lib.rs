//! `vikram-memory`: Plane 3 cognitive memory fabric combining a Bi-Temporal
//! Knowledge Graph (`BiTemporalStore`), Git-backed context repository (`MemFs`),
//! 4-Phase Sleep-Time `Dreamer`, and Eval-Gated Procedural `SkillCompiler`.

pub mod commitments;
pub mod dreamer;
pub mod facts;
pub mod folding;
pub mod graph;
pub mod memfs;
pub mod redaction;
pub mod skill_compiler;

pub use commitments::{CommitmentStore, KernelCommitmentStore};
pub use dreamer::{
    DreamReport, Dreamer, DreamerHealthSummary, MAX_MEMORY_LINES, prune_memory_lines,
    scrub_secrets, summarize_health,
};
pub use facts::{Fact, FactStore, InMemoryFactStore};
pub use folding::{FoldedSummary, fold_turns};
pub use graph::{
    BiTemporalStore, DEFAULT_ACT_R_DECAY, GRAPH_CHANNEL_CAPACITY, KgFact, PurgeReport,
    SkillTelemetryRow, act_r_activation, rank_by_act_r,
};
pub use memfs::{GitCommit, MemFs};
pub use redaction::{is_greeting_memory_line, is_secret, redact_text, strip_greeting_memory_lines};
pub use skill_compiler::{
    CandidateSkill, DEFAULT_MIN_PASS_RATE, EvalCaseResult, HoldoutCase, MIN_RUNS_FOR_QUARANTINE,
    QUARANTINE_SUCCESS_THRESHOLD, ReplaySkillEvaluator, SandboxedSkillEvalCase,
    SandboxedSkillEvaluator, SkillCompiler, SkillDecision, SkillEvaluator, SkillTelemetry,
    SkillTelemetryEntry, TELEMETRY_WINDOW_SIZE, get_skill_telemetry, is_skill_quarantined,
    record_skill_telemetry,
};

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::Path;
use thiserror::Error;
use vikram_kernel::KernelStore;

pub(crate) fn format_sha256_hex(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),

    #[error("memory store actor has shut down")]
    StoreClosed,

    #[error("git command failed ({command}): {stderr}")]
    GitFailed { command: String, stderr: String },

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),
}

pub type Result<T> = std::result::Result<T, MemoryError>;

/// Unified Plane 3 cognitive memory fabric.
#[derive(Clone, Debug)]
pub struct MemoryFabric {
    pub graph: BiTemporalStore,
    pub memfs: MemFs,
    pub dreamer: Dreamer,
    pub skill_compiler: SkillCompiler,
}

impl MemoryFabric {
    /// Open a persistent `MemoryFabric` rooted at `root`:
    /// - Knowledge graph SQLite WAL database at `<root>/kg.db`
    /// - Git-backed MemFS repository at `<root>/memfs`
    pub async fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_min_pass_rate(root, DEFAULT_MIN_PASS_RATE).await
    }

    /// Open a persistent `MemoryFabric` with a custom skill admission pass-rate threshold.
    pub async fn open_with_min_pass_rate(
        root: impl AsRef<Path>,
        min_pass_rate: f32,
    ) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let dir_to_create = root.clone();
        tokio::task::spawn_blocking(move || std::fs::create_dir_all(&dir_to_create))
            .await
            .map_err(std::io::Error::other)??;
        let graph = BiTemporalStore::open(root.join("kg.db")).await?;
        let memfs = MemFs::init(root.join("memfs")).await?;
        Ok(Self {
            graph,
            memfs,
            dreamer: Dreamer::new(),
            skill_compiler: SkillCompiler::new(min_pass_rate),
        })
    }

    /// Open a `MemoryFabric` with an ephemeral in-memory `BiTemporalStore` and a
    /// Git-backed `MemFs` at `memfs_root`.
    pub async fn open_in_memory(memfs_root: impl AsRef<Path>) -> Result<Self> {
        let graph = BiTemporalStore::open_in_memory().await?;
        let memfs = MemFs::init(memfs_root).await?;
        Ok(Self {
            graph,
            memfs,
            dreamer: Dreamer::new(),
            skill_compiler: SkillCompiler::default(),
        })
    }

    /// Run a 4-phase sleep-time Dreamer consolidation cycle for `session_id`.
    pub async fn dream(
        &self,
        store: &KernelStore,
        session_id: &str,
        now_ms: u64,
    ) -> Result<DreamReport> {
        self.dreamer
            .run_cycle(store, session_id, &self.graph, &self.memfs, now_ms)
            .await
    }

    /// Compile and gate a candidate procedural skill against `evaluator`.
    pub async fn compile_skill(
        &self,
        candidate: &CandidateSkill,
        evaluator: &dyn SkillEvaluator,
    ) -> Result<SkillDecision> {
        self.skill_compiler
            .compile_and_gate(candidate, evaluator, &self.memfs)
            .await
    }

    /// Record a skill invocation durably in `self.graph`.
    pub async fn record_skill_invocation(
        &self,
        name: &str,
        ok: bool,
        updated_ms: u64,
    ) -> Result<SkillTelemetryRow> {
        self.skill_compiler
            .record_invocation_durable(&self.graph, name, ok, updated_ms)
            .await
    }

    /// Check whether a skill is durably quarantined in `self.graph`.
    pub async fn is_skill_quarantined(&self, name: &str) -> Result<bool> {
        self.skill_compiler
            .is_quarantined_durable(&self.graph, name)
            .await
    }

    /// Soft-sweep expired knowledge-graph facts into tombstones, preserving audit history.
    pub async fn sweep_expired(&self, now_ms: u64) -> Result<PurgeReport> {
        self.graph.purge_expired(now_ms, None, false).await
    }

    /// Gracefully shut down the underlying knowledge-graph writer thread.
    pub async fn shutdown(&self) -> Result<()> {
        self.graph.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vikram_kernel::{EventMsg, TurnOutcome};

    #[tokio::test]
    async fn memory_fabric_end_to_end_smoke() {
        let dir = TempDir::new().unwrap();
        let fabric = MemoryFabric::open(dir.path()).await.unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();

        store
            .append_event(
                "ses-fabric",
                1,
                500,
                &EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: Default::default(),
                },
            )
            .await
            .unwrap();

        let report = fabric.dream(&store, "ses-fabric", 1_000).await.unwrap();
        assert_eq!(report.facts_consolidated, 1);
        assert!(report.git_commit_sha.is_some());

        let decision = fabric
            .compile_skill(
                &CandidateSkill {
                    name: "verify-build".to_owned(),
                    trigger_globs: vec!["Cargo.toml".to_owned()],
                    playbook_md: "Run `cargo test -p vikram-memory`.\n".to_owned(),
                    holdout_cases: vec![HoldoutCase {
                        id: "h1".to_owned(),
                        input: "verify memory crate".to_owned(),
                        expected_contains: "cargo test -p vikram-memory".to_owned(),
                    }],
                },
                &ReplaySkillEvaluator::new(),
            )
            .await
            .unwrap();
        assert!(matches!(decision, SkillDecision::Admitted { .. }));

        fabric.shutdown().await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn memory_fabric_sweep_expired_tombstones_and_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let fabric = MemoryFabric::open(dir.path()).await.unwrap();

        let fact = fabric
            .graph
            .assert_fact_scoped(
                "svc",
                "temp_pred",
                "temp_value",
                0.9,
                100,
                100,
                "test",
                "session:s1",
                Some(500),
            )
            .await
            .unwrap();

        let report = fabric.sweep_expired(1_000).await.unwrap();
        assert_eq!(
            report,
            PurgeReport {
                tombstoned: 1,
                purged: 0
            }
        );
        assert_eq!(
            fabric.sweep_expired(1_000).await.unwrap(),
            PurgeReport::default()
        );

        let history = fabric.graph.all_history("svc").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, fact.id);
        assert_eq!(history[0].valid_to_ms, Some(500));
        assert_eq!(history[0].tx_to_ms, Some(1_000));
        assert!(
            fabric
                .graph
                .query_at("temp_pred", 1_000, 10)
                .await
                .unwrap()
                .is_empty()
        );

        fabric.shutdown().await.unwrap();
    }
}
