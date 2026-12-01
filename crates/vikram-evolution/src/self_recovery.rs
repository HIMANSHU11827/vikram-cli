//! Self-Recovery Engine: Recover from failed changes and operational problems.
//!
//! PARTIALLY LIVE: `vikram evolution recover` calls
//! [`SelfRecoveryEngine::recover_after_restart`]. Snapshots are real: each
//! [`SelfRecoveryEngine::create_snapshot`] captures a [`StateFingerprint`]
//! of the shared store (experience/memory/event counts, proposal and
//! reflection-job tallies, per-skill head versions) and persists the whole
//! [`SystemSnapshot`] to the store's `engine_records` table, so snapshots
//! survive restarts and [`SelfRecoveryEngine::detect_state_drift`] can
//! honestly report "state changed while away" by diffing the newest
//! persisted fingerprint against the live store.
//!
//! Durable history too: every [`FailedChange`] and [`RecoveryOperation`] is
//! written as one `engine_records` row at creation and at every status
//! transition, under [`FAILED_CHANGE_NAMESPACE`] and
//! [`OPERATION_NAMESPACE`], and reloaded by
//! [`SelfRecoveryEngine::hydrate`]. So
//! [`SelfRecoveryEngine::recover_after_restart`] reports the operations
//! recorded before a restart instead of an empty list.
//!
//! Two rollbacks are real: [`SelfRecoveryEngine::rollback_skill_version`]
//! reads the target [`SkillVersion`]'s recorded content back out of the
//! store and writes it as a new head version — the same append-only restore
//! `SkillEvolution::rollback` performs, scoped to what this engine can reach
//! (the version table; `SKILL.md` materialization needs a skills root it does
//! not hold). [`SelfRecoveryEngine::restore_memory_state`] rewrites the live
//! layered-memory set a snapshot recorded: snapshots now persist the full
//! live [`MemoryEntry`] rows under `memory_state.live_memory`, and the
//! restore deletes post-snapshot live entries and writes the recorded ones
//! back inside one transaction. Snapshots written before that capture hold
//! tally counts only and record a `Pending` operation whose reason says so.
//!
//! Configuration restores go through the same [`crate::self_config::ConfigSurface`]
//! the config engine uses: the engine holds a [`SelfConfigurationEngine`] over the
//! shared store, so [`SelfRecoveryEngine::attach_surface`] gives it exactly the
//! authority `self_config` has — never more. With a surface attached,
//! [`SelfRecoveryEngine::create_snapshot`] records the live value of every key the
//! surface enumerates under `configuration.config_values`,
//! [`SelfRecoveryEngine::restore_configuration`] writes those recorded values back
//! through the surface, and [`SelfRecoveryEngine::rollback_change`] delegates to
//! the config engine's own rollback (which restores the value read before the
//! write and only for changes a surface actually applied). Without a surface —
//! the daemon — those operations stay `Pending` with a reason that names exactly
//! what is missing.
//!
//! [`SystemSnapshot::git_commit`] is real when the engine is given a workspace
//! root ([`SelfRecoveryEngine::attach_workspace_root`]): capture runs
//! `git rev-parse HEAD` there and records the repository toplevel under
//! [`SystemSnapshot::git_repo_root`]. [`SelfRecoveryEngine::restore_source`]
//! honours the non-destructive constraint: it never checks out or reverts into
//! the user's repository. Instead it runs `git worktree add --detach` at the
//! recorded commit into a fresh directory under the temp dir, so the operator
//! gets a real, inspectable copy of the snapshot-time source and merges or
//! cherry-picks from it themselves. The live working tree is untouched; a
//! snapshot with no recorded commit, or one whose repository can no longer be
//! found, records `Pending`/`Failed` saying exactly why.

use crate::error::{EvolutionError, Result};
use crate::metrics::{ProposalStats, ReflectionStats};
use crate::self_config::{ConfigSurface, SelfConfigurationEngine};
use crate::store::{
    EvolutionStore, delete_memory_conn, find_memory_lifecycle_conn, from_json_value,
    list_memory_lifecycle_conn, save_memory_conn, set_memory_lifecycle_conn, to_json_value,
};
use crate::types::{MemoryEntry, MemoryLifecycle, SkillVersion, gen_id, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// `engine_records` namespace holding every persisted [`SystemSnapshot`].
const SNAPSHOT_NAMESPACE: &str = "self_recovery.snapshot";
/// `engine_records` namespace holding every persisted [`RecoveryOperation`].
const OPERATION_NAMESPACE: &str = "self_recovery.operation";
/// `engine_records` namespace holding every persisted [`FailedChange`].
const FAILED_CHANGE_NAMESPACE: &str = "self_recovery.failed_change";

/// Store-derived state captured at snapshot time. Every field is a count or
/// version read back from the [`EvolutionStore`]; the fingerprint exists so
/// [`SelfRecoveryEngine::detect_state_drift`] can diff "then" against "now"
/// without pretending to know *why* anything changed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateFingerprint {
    pub captured_ms: u64,
    pub experiences: usize,
    pub live_memories: usize,
    pub learning_events: usize,
    pub self_check_events: usize,
    pub proposals: ProposalStats,
    pub reflection_jobs: ReflectionStats,
    /// Highest recorded version per skill name.
    pub skill_versions: HashMap<String, u32>,
}

/// What changed between the newest persisted snapshot and the live store.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateDrift {
    pub snapshot_id: String,
    pub snapshot_ms: u64,
    pub detected_ms: u64,
    /// Human-readable diffs, e.g. `"experiences: 3 -> 5"` or
    /// `"skill 'demo': v1 -> v2"`.
    pub changes: Vec<String>,
}

/// System snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SystemSnapshot {
    pub id: String,
    pub timestamp_ms: u64,
    pub configuration: serde_json::Value,
    pub skills_version: HashMap<String, u32>,
    pub git_commit: Option<String>,
    /// `git rev-parse --show-toplevel` output captured alongside
    /// [`SystemSnapshot::git_commit`]: the absolute repository root the SHA
    /// belongs to, so a later restore can find the repo even when the
    /// operator's cwd has moved. `#[serde(default)]` keeps payloads written
    /// before this field existed readable — they carry `None`.
    #[serde(default)]
    pub git_repo_root: Option<String>,
    pub memory_state: serde_json::Value,
    /// The store-state fingerprint captured alongside the snapshot fields.
    /// `#[serde(default)]` keeps payloads written before this field existed
    /// readable — they simply carry no fingerprint to diff against.
    #[serde(default)]
    pub state_fingerprint: Option<StateFingerprint>,
}

/// Recovery operation types.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryType {
    ConfigurationRollback,
    SkillVersionRollback,
    SourceCodeRollback,
    MemoryStateRestoration,
    ProviderReconfiguration,
    ToolReenablement,
}

/// Recovery operation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryOperation {
    pub id: String,
    pub recovery_type: RecoveryType,
    pub target: String,
    pub from_snapshot: String,
    pub reason: String,
    pub status: RecoveryStatus,
    pub started_ms: u64,
    pub completed_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// Failed change detection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailedChange {
    pub id: String,
    pub change_id: String,
    pub failure_reason: String,
    pub detected_ms: u64,
    pub auto_rollback_eligible: bool,
}

pub struct SelfRecoveryEngine {
    store: EvolutionStore,
    /// The config engine this recovery delegates to: it owns the shared
    /// `self_config.change` records and the attached [`ConfigSurface`], so a
    /// config rollback here is the same write `self_config` would perform —
    /// the recovery engine never holds authority the config engine lacks.
    config: SelfConfigurationEngine,
    /// Workspace root `git rev-parse HEAD` runs against at snapshot time.
    /// `None` — the daemon — means `git_commit` stays `None`.
    workspace_root: Option<PathBuf>,
    snapshots: Vec<SystemSnapshot>,
    recovery_operations: Vec<RecoveryOperation>,
    failed_changes: Vec<FailedChange>,
    /// Set by [`SelfRecoveryEngine::recover_after_restart`]; the drift found
    /// between the newest persisted snapshot and the live store, if any.
    last_drift: Option<StateDrift>,
    /// Whether `snapshots`, `recovery_operations`, and `failed_changes` have
    /// been hydrated from `engine_records`.
    hydrated: bool,
}

impl SelfRecoveryEngine {
    pub fn new(store: EvolutionStore) -> Self {
        Self {
            config: SelfConfigurationEngine::new(store.clone()),
            store,
            workspace_root: None,
            snapshots: Vec::new(),
            recovery_operations: Vec::new(),
            failed_changes: Vec::new(),
            last_drift: None,
            hydrated: false,
        }
    }

    /// The shared store every subsystem reads and writes through.
    pub fn store(&self) -> &EvolutionStore {
        &self.store
    }

    /// Give the engine the same live configuration surface `self_config`
    /// uses. Without one, config snapshots record tallies only and config
    /// restores stay `Pending` — the honest state of the daemon and any host
    /// that attaches nothing.
    pub fn attach_surface(&mut self, surface: Arc<dyn ConfigSurface>) {
        self.config.attach_surface(surface);
    }

    /// Whether a host attached a [`ConfigSurface`].
    pub fn has_surface(&self) -> bool {
        self.config.has_surface()
    }

    /// The live surface, if a host attached one.
    pub fn surface(&self) -> Option<Arc<dyn ConfigSurface>> {
        self.config.surface()
    }

    /// The workspace root snapshot capture resolves `git rev-parse HEAD`
    /// against. Attaching nothing keeps `git_commit` `None`.
    pub fn attach_workspace_root(&mut self, root: PathBuf) {
        self.workspace_root = Some(root);
    }

    /// Load persisted snapshots, recovery operations, and failed changes into
    /// memory once. Mutating entry points call this first so post-restart
    /// callers see the durable history; a corrupt payload is an error, not a
    /// silently-empty list.
    fn hydrate(&mut self) -> Result<()> {
        if self.hydrated {
            return Ok(());
        }
        let mut snapshots = Vec::new();
        for (id, payload) in self.store.list_engine_records(SNAPSHOT_NAMESPACE)? {
            let mut snapshot: SystemSnapshot = from_json_value(payload)?;
            if snapshot.id.is_empty() {
                snapshot.id = id;
            }
            snapshots.push(snapshot);
        }
        let recovery_operations = self.load_operations()?;
        let failed_changes = self.load_failed_changes()?;
        self.snapshots = snapshots;
        self.recovery_operations = recovery_operations;
        self.failed_changes = failed_changes;
        self.hydrated = true;
        Ok(())
    }

    fn load_operations(&self) -> Result<Vec<RecoveryOperation>> {
        self.store
            .list_engine_records(OPERATION_NAMESPACE)?
            .into_iter()
            .map(|(_, payload)| from_json_value(payload))
            .collect()
    }

    fn load_failed_changes(&self) -> Result<Vec<FailedChange>> {
        self.store
            .list_engine_records(FAILED_CHANGE_NAMESPACE)?
            .into_iter()
            .map(|(_, payload)| from_json_value(payload))
            .collect()
    }

    fn persist_operation(&self, operation: &RecoveryOperation) -> Result<()> {
        self.store.save_engine_record(
            OPERATION_NAMESPACE,
            &operation.id,
            &to_json_value(operation)?,
        )
    }

    fn persist_failed_change(&self, change: &FailedChange) -> Result<()> {
        self.store
            .save_engine_record(FAILED_CHANGE_NAMESPACE, &change.id, &to_json_value(change)?)
    }

    /// Append an operation to memory and persist it; a store failure rolls
    /// the in-memory append back so the two never disagree.
    fn push_operation(&mut self, operation: RecoveryOperation) -> Result<()> {
        self.recovery_operations.push(operation.clone());
        if let Err(e) = self.persist_operation(&operation) {
            self.recovery_operations.pop();
            return Err(e);
        }
        Ok(())
    }

    fn pending_operation(
        &mut self,
        recovery_type: RecoveryType,
        target: &str,
        from_snapshot: &str,
        reason: String,
    ) -> Result<RecoveryOperation> {
        let operation = RecoveryOperation {
            id: gen_id("recovery"),
            recovery_type,
            target: target.to_string(),
            from_snapshot: from_snapshot.to_string(),
            reason,
            status: RecoveryStatus::Pending,
            started_ms: now_ms(),
            completed_ms: None,
        };
        self.push_operation(operation.clone())?;
        Ok(operation)
    }

    /// Fingerprint the store as it stands right now.
    fn current_fingerprint(&self) -> Result<StateFingerprint> {
        let proposals = self.store.proposal_stats()?;
        let reflection_jobs = self.store.reflection_stats()?;
        let skill_versions: HashMap<String, u32> =
            self.store.latest_skill_versions()?.into_iter().collect();
        Ok(StateFingerprint {
            captured_ms: now_ms(),
            experiences: self.store.count_experiences()?,
            live_memories: self.store.count_memory()?,
            learning_events: self.store.count_events()?,
            self_check_events: self.store.count_events_of_kind("self_check")?,
            proposals,
            reflection_jobs,
            skill_versions,
        })
    }

    /// Create a snapshot of current system state and persist it.
    pub fn create_snapshot(&mut self) -> Result<SystemSnapshot> {
        self.hydrate()?;
        let fingerprint = self.current_fingerprint()?;
        // The live memory rows themselves, not just the count: a memory
        // restore needs the recorded content to write back (deleted rows
        // cannot be rebuilt from an id). `live_entries` stays for readers of
        // older payloads and matches `live_memory.len()`.
        let live_memory = self.store.list_memory(None)?;
        let mut configuration = serde_json::json!({
            "experiences": fingerprint.experiences,
            "learning_events": fingerprint.learning_events,
            "self_check_events": fingerprint.self_check_events,
            "proposals_pending": fingerprint.proposals.pending,
            "proposals_applied": fingerprint.proposals.applied,
            "reflection_backlog": fingerprint.reflection_jobs.backlog(),
            "reflection_failed": fingerprint.reflection_jobs.failed,
        });
        // Real config state only exists behind a surface: capture the live
        // value of every key the surface enumerates. No surface (or a surface
        // that cannot enumerate) leaves `config_values` absent, which is what
        // `restore_configuration` reads as "nothing recorded to restore".
        if let Some(surface) = self.config.surface() {
            let mut values = serde_json::Map::new();
            for key in surface.keys() {
                if let Some(value) = surface.read(&key) {
                    values.insert(key, serde_json::Value::String(value));
                }
            }
            configuration["config_values"] = serde_json::Value::Object(values);
        }
        let snapshot = SystemSnapshot {
            id: gen_id("snapshot"),
            timestamp_ms: now_ms(),
            configuration,
            skills_version: fingerprint.skill_versions.clone().into_iter().collect(),
            git_commit: self.get_current_git_commit(),
            git_repo_root: self.get_git_repo_root(),
            memory_state: serde_json::json!({
                "live_entries": live_memory.len(),
                "live_memory": live_memory,
            }),
            state_fingerprint: Some(fingerprint),
        };

        self.store.save_engine_record(
            SNAPSHOT_NAMESPACE,
            &snapshot.id,
            &to_json_value(&snapshot)?,
        )?;
        self.snapshots.push(snapshot.clone());
        Ok(snapshot)
    }

    /// Detect drift between the newest persisted snapshot's fingerprint and
    /// the live store. `Ok(None)` means no snapshot exists yet or nothing
    /// changed; `Some` lists exactly which tallies moved.
    pub fn detect_state_drift(&mut self) -> Result<Option<StateDrift>> {
        self.hydrate()?;
        let Some(snapshot) = self.snapshots.last() else {
            return Ok(None);
        };
        let Some(old) = &snapshot.state_fingerprint else {
            return Ok(None);
        };
        let new = self.current_fingerprint()?;
        let changes = diff_fingerprints(old, &new);
        if changes.is_empty() {
            return Ok(None);
        }
        Ok(Some(StateDrift {
            snapshot_id: snapshot.id.clone(),
            snapshot_ms: snapshot.timestamp_ms,
            detected_ms: now_ms(),
            changes,
        }))
    }

    /// Drift found by the most recent [`SelfRecoveryEngine::recover_after_restart`].
    pub fn last_drift_report(&self) -> Option<&StateDrift> {
        self.last_drift.as_ref()
    }

    /// Detect a failed change.
    pub fn detect_failed_change(
        &mut self,
        change_id: &str,
        reason: &str,
        auto_rollback_eligible: bool,
    ) -> Result<FailedChange> {
        self.hydrate()?;
        let failed = FailedChange {
            id: gen_id("failed"),
            change_id: change_id.to_string(),
            failure_reason: reason.to_string(),
            detected_ms: now_ms(),
            auto_rollback_eligible,
        };

        self.failed_changes.push(failed.clone());
        if let Err(e) = self.persist_failed_change(&failed) {
            self.failed_changes.pop();
            return Err(e);
        }
        Ok(failed)
    }

    /// Roll back a failed change — for real when `change_id` names an applied
    /// `self_config.change` record and a [`ConfigSurface`] is attached.
    ///
    /// The delegation goes through [`SelfConfigurationEngine::rollback_change`],
    /// so the write is exactly what the config engine would do: the surface
    /// restores the value read before the write, and only changes a surface
    /// actually applied qualify. Every refusal — no surface, an intent-only
    /// record, no recorded previous value, a surface veto — lands here as a
    /// `Pending` operation whose reason carries the config engine's own words;
    /// an id no config change matches is `Pending` too, since the failed
    /// change may refer to something this store never recorded.
    pub fn rollback_change(&mut self, change_id: &str) -> Result<RecoveryOperation> {
        self.hydrate()?;
        let snapshot = self
            .snapshots
            .last()
            .ok_or_else(|| EvolutionError::NotFound("No snapshot available".to_string()))?;

        let snapshot_id = snapshot.id.clone();
        let (status, reason) = match self.config.rollback_change(change_id) {
            Ok(()) => (
                RecoveryStatus::Completed,
                format!(
                    "configuration change {change_id} rolled back through the \
                     attached ConfigSurface (pre-write value restored)"
                ),
            ),
            Err(EvolutionError::NotFound(_)) => (
                RecoveryStatus::Pending,
                format!(
                    "no configuration change {change_id} is on record — the \
                     failed change does not name an applied self_config change, \
                     so there is no recorded value to restore"
                ),
            ),
            Err(e) => (RecoveryStatus::Pending, e.to_string()),
        };
        let completed = status == RecoveryStatus::Completed;
        let operation = RecoveryOperation {
            id: gen_id("recovery"),
            recovery_type: RecoveryType::ConfigurationRollback,
            target: change_id.to_string(),
            from_snapshot: snapshot_id,
            reason,
            status,
            started_ms: now_ms(),
            completed_ms: completed.then(now_ms),
        };
        self.push_operation(operation.clone())?;
        Ok(operation)
    }

    /// Recover after a restart.
    ///
    /// Persisted snapshots, failed changes, and recovery operations are
    /// reloaded first; snapshots are diffed against the live store
    /// ([`SelfRecoveryEngine::last_drift_report`] exposes the result) and
    /// every reloaded failed change marked auto-rollback-eligible goes through
    /// [`SelfRecoveryEngine::rollback_change`] — a real config restore when the
    /// change id names an applied `self_config` change and a surface is
    /// attached, `Pending` intent otherwise. Returns the persisted recovery
    /// history plus whatever this pass queued; it is empty only when nothing
    /// was ever recorded.
    pub fn recover_after_restart(&mut self) -> Result<Vec<RecoveryOperation>> {
        self.last_drift = self.detect_state_drift()?;

        let eligible_changes: Vec<String> = self
            .failed_changes
            .iter()
            .filter(|f| f.auto_rollback_eligible)
            .map(|f| f.change_id.clone())
            .collect();

        for change_id in eligible_changes {
            self.rollback_change(&change_id)?;
        }

        Ok(self.recovery_operations.clone())
    }

    /// Resume an interrupted operation.
    pub fn resume_interrupted_operation(&mut self, operation_id: &str) -> Result<()> {
        self.hydrate()?;
        let Some(index) = self
            .recovery_operations
            .iter()
            .position(|o| o.id == operation_id)
        else {
            return Ok(());
        };
        let previous = self.recovery_operations[index].status.clone();
        self.recovery_operations[index].status = RecoveryStatus::InProgress;
        let updated = self.recovery_operations[index].clone();
        if let Err(e) = self.persist_operation(&updated) {
            self.recovery_operations[index].status = previous;
            return Err(e);
        }
        Ok(())
    }

    /// Verify that recovery was successful.
    pub fn verify_recovery(&self, recovery_id: &str) -> Result<bool> {
        if let Some(op) = self
            .recovery_operations
            .iter()
            .find(|o| o.id == recovery_id)
        {
            Ok(op.status == RecoveryStatus::Completed)
        } else {
            Ok(false)
        }
    }

    /// Restore configuration from a snapshot — for real when the snapshot
    /// captured `configuration.config_values` and a [`ConfigSurface`] is
    /// attached.
    ///
    /// Each recorded key/value is written back through the surface, so the
    /// restore carries exactly the authority the config engine has: a key the
    /// surface refuses stays refused and is named in the operation's reason.
    /// Snapshots taken without a surface (or by a surface that enumerated no
    /// keys) recorded no values and stay `Pending` saying so; an unknown
    /// snapshot id is [`EvolutionError::NotFound`] and records nothing. Writes
    /// are not transactional — when some keys are refused the operation is
    /// `Failed` and its reason lists both what was written and what was not.
    pub fn restore_configuration(&mut self, snapshot_id: &str) -> Result<RecoveryOperation> {
        self.hydrate()?;
        let snapshot = self
            .snapshots
            .iter()
            .find(|s| s.id == snapshot_id)
            .ok_or_else(|| EvolutionError::NotFound("Snapshot not found".to_string()))?
            .clone();

        let recorded = snapshot
            .configuration
            .get("config_values")
            .and_then(|v| v.as_object())
            .cloned();
        let Some(values) = recorded.filter(|v| !v.is_empty()) else {
            let reason = if snapshot.configuration.get("config_values").is_some() {
                format!(
                    "snapshot {} captured zero configuration values — the \
                     attached surface enumerated no readable keys, so there is \
                     nothing to restore",
                    snapshot.id
                )
            } else {
                format!(
                    "snapshot {} recorded no configuration key/value state \
                     (no ConfigSurface was attached at capture), so there is \
                     nothing to restore",
                    snapshot.id
                )
            };
            return self.pending_operation(
                RecoveryType::ConfigurationRollback,
                "configuration",
                snapshot_id,
                reason,
            );
        };

        let Some(surface) = self.config.surface() else {
            return self.pending_operation(
                RecoveryType::ConfigurationRollback,
                "configuration",
                snapshot_id,
                format!(
                    "snapshot {} recorded {} configuration value(s) but no \
                     ConfigSurface is attached — the values cannot be written \
                     back",
                    snapshot.id,
                    values.len()
                ),
            );
        };

        let mut restored = 0usize;
        let mut refused: Vec<String> = Vec::new();
        for (key, value) in &values {
            let value = value.as_str().unwrap_or_default();
            match surface.write(key, value) {
                Ok(()) => restored += 1,
                Err(e) => refused.push(format!("{key}: {e}")),
            }
        }

        let (status, reason) = if refused.is_empty() {
            (
                RecoveryStatus::Completed,
                format!(
                    "configuration restore from snapshot {}: {restored} value(s) \
                     written back through the attached ConfigSurface",
                    snapshot.id
                ),
            )
        } else {
            (
                RecoveryStatus::Failed,
                format!(
                    "configuration restore from snapshot {}: {restored} of {} \
                     value(s) written back; refused — {}",
                    snapshot.id,
                    values.len(),
                    refused.join("; ")
                ),
            )
        };
        let completed = status == RecoveryStatus::Completed;
        let operation = RecoveryOperation {
            id: gen_id("recovery"),
            recovery_type: RecoveryType::ConfigurationRollback,
            target: "configuration".to_string(),
            from_snapshot: snapshot.id.clone(),
            reason,
            status,
            started_ms: now_ms(),
            completed_ms: completed.then(now_ms),
        };
        self.push_operation(operation.clone())?;
        Ok(operation)
    }

    /// Restore the live layered-memory set a snapshot recorded — for real.
    ///
    /// Snapshots persist the full live [`MemoryEntry`] rows under
    /// `memory_state.live_memory`, so the restore has the recorded content to
    /// write back. Inside one transaction it deletes every live entry the
    /// snapshot does not know (post-snapshot learning — the same row removal
    /// `forget` performs) and writes each recorded entry back, which
    /// resurrects rows superseded or archived since the snapshot and
    /// re-inserts rows deleted outright. An archived row comes back
    /// `active`; a `stale` row stays `stale` — both are live again. Entries
    /// whose `expires_ms` has passed stay dead: expiry is a fact about time,
    /// not state this engine can rewind, and the reason says how many.
    ///
    /// Snapshots written before the capture existed hold tally counts only;
    /// those record a `Pending` operation whose reason names the missing
    /// data instead of pretending a restore ran. An unknown snapshot id is
    /// [`EvolutionError::NotFound`] and records nothing.
    pub fn restore_memory_state(&mut self, snapshot_id: &str) -> Result<RecoveryOperation> {
        self.hydrate()?;
        let snapshot = self
            .snapshots
            .iter()
            .find(|s| s.id == snapshot_id)
            .ok_or_else(|| EvolutionError::NotFound("Snapshot not found".to_string()))?;
        let Some(recorded) = snapshot.memory_state.get("live_memory").cloned() else {
            return self.pending_operation(
                RecoveryType::MemoryStateRestoration,
                "memory",
                snapshot_id,
                format!(
                    "snapshot {snapshot_id} predates memory-entry capture: \
                     memory_state holds the live_entries tally only, not the \
                     entries themselves — nothing to restore from"
                ),
            );
        };
        let entries: Vec<MemoryEntry> = from_json_value(recorded)?;
        let snapshot_id = snapshot.id.clone();

        let now = now_ms();
        let target: HashMap<String, MemoryEntry> =
            entries.into_iter().map(|e| (e.id.clone(), e)).collect();
        let (restored, retired, still_expired) = self.store.transact(|conn| {
            let mut retired = 0usize;
            let mut still_expired = 0usize;
            // Live right now uses the same predicate as the store's live
            // listings: not superseded, not archived, not expired.
            for row in list_memory_lifecycle_conn(conn, None)? {
                let live = !row.superseded
                    && row.lifecycle != MemoryLifecycle::Archived
                    && row.expires_ms.is_none_or(|exp| exp > now);
                if live && !target.contains_key(&row.id) {
                    delete_memory_conn(conn, &row.id)?;
                    retired += 1;
                }
            }
            let mut restored = 0usize;
            for entry in target.values() {
                // The recorded row is the live shape (superseded_by is
                // always None); clearing it again keeps a hand-edited
                // payload from writing a dead pointer back.
                let mut write_back = entry.clone();
                write_back.superseded_by = None;
                let was_archived = find_memory_lifecycle_conn(conn, &entry.id)?
                    .is_some_and(|r| r.lifecycle == MemoryLifecycle::Archived);
                save_memory_conn(conn, &write_back)?;
                if was_archived {
                    set_memory_lifecycle_conn(conn, &entry.id, MemoryLifecycle::Active)?;
                }
                if write_back.is_expired(now) {
                    still_expired += 1;
                }
                restored += 1;
            }
            Ok((restored, retired, still_expired))
        })?;

        let mut reason = format!(
            "memory restore from snapshot {snapshot_id}: {restored} recorded entries \
             written back, {retired} post-snapshot live entries deleted"
        );
        if still_expired > 0 {
            reason.push_str(&format!(
                ", {still_expired} recorded entries are past expires_ms and remain dead"
            ));
        }

        let operation = RecoveryOperation {
            id: gen_id("recovery"),
            recovery_type: RecoveryType::MemoryStateRestoration,
            target: "memory".to_string(),
            from_snapshot: snapshot_id,
            reason,
            status: RecoveryStatus::Completed,
            started_ms: now_ms(),
            completed_ms: Some(now_ms()),
        };
        self.push_operation(operation.clone())?;
        Ok(operation)
    }

    /// Restore source to a snapshot's recorded commit — non-destructively.
    ///
    /// The only honest source restore this engine may run is one that never
    /// touches the user's repository: `git worktree add --detach` materializes
    /// the recorded [`SystemSnapshot::git_commit`] into a fresh directory
    /// under the temp dir, leaving the live working tree, index, and branch
    /// exactly as they were. The operation records `Completed` with the
    /// worktree path in its reason; merging or cherry-picking from it is the
    /// operator's call, and `git -C <repo> worktree remove --force <path>`
    /// cleans up.
    ///
    /// The repository is located by [`SystemSnapshot::git_repo_root`] first —
    /// captured at snapshot time — and falls back to the attached workspace
    /// root's toplevel for snapshots written before repo-root capture. A
    /// snapshot with no recorded commit stays `Pending` saying so; a recorded
    /// commit whose repository cannot be found or whose worktree add fails
    /// records `Failed` with git's own error. An unknown snapshot id is
    /// [`EvolutionError::NotFound`] and records nothing.
    pub fn restore_source(&mut self, snapshot_id: &str) -> Result<RecoveryOperation> {
        self.hydrate()?;
        let snapshot = self
            .snapshots
            .iter()
            .find(|s| s.id == snapshot_id)
            .ok_or_else(|| EvolutionError::NotFound("Snapshot not found".to_string()))?
            .clone();

        let sid = snapshot.id.clone();
        let Some(sha) = snapshot.git_commit.clone() else {
            return self.pending_operation(
                RecoveryType::SourceCodeRollback,
                "source",
                &sid,
                format!(
                    "snapshot {sid} recorded no git commit (no workspace repository \
                     was attached at capture), so there is no source state to \
                     restore to"
                ),
            );
        };

        let repo_root = snapshot
            .git_repo_root
            .clone()
            .or_else(|| self.get_git_repo_root())
            .map(PathBuf::from);
        let Some(repo_root) = repo_root else {
            return self.pending_operation(
                RecoveryType::SourceCodeRollback,
                "source",
                &sid,
                format!(
                    "snapshot {sid} recorded git commit {sha} but no repository \
                     root is known — the snapshot predates repo-root capture and \
                     no workspace root is attached now to resolve one"
                ),
            );
        };

        let operation_id = gen_id("recovery");
        let worktree = std::env::temp_dir().join(format!("vikram-source-restore-{operation_id}"));
        let add = git_output(
            &repo_root,
            [
                std::ffi::OsString::from("worktree"),
                std::ffi::OsString::from("add"),
                std::ffi::OsString::from("--detach"),
                worktree.clone().into_os_string(),
                std::ffi::OsString::from(&sha),
            ],
        );

        let (status, reason) = match add {
            Ok(_) => (
                RecoveryStatus::Completed,
                format!(
                    "source restore from snapshot {sid}: detached worktree at {} \
                     checked out {sha}; the live working tree was not touched — \
                     inspect, merge, or cherry-pick from the worktree, then \
                     remove it with `git -C {} worktree remove --force {}`",
                    worktree.display(),
                    repo_root.display(),
                    worktree.display()
                ),
            ),
            Err(err) => (
                RecoveryStatus::Failed,
                format!(
                    "source restore from snapshot {sid} failed: `git -C {} \
                     worktree add --detach {} {sha}` — {err}; the live working \
                     tree was not touched",
                    repo_root.display(),
                    worktree.display()
                ),
            ),
        };
        let completed = status == RecoveryStatus::Completed;
        let operation = RecoveryOperation {
            id: operation_id,
            recovery_type: RecoveryType::SourceCodeRollback,
            target: "source".to_string(),
            from_snapshot: sid,
            reason,
            status,
            started_ms: now_ms(),
            completed_ms: completed.then(now_ms),
        };
        self.push_operation(operation.clone())?;
        Ok(operation)
    }

    /// Roll back a skill to a recorded version — for real, at the store level.
    ///
    /// The target version's content is read back out of `skill_versions` and
    /// written as a *new* head version (append-only, so the rollback itself is
    /// reversible), the same convention `SkillEvolution::rollback` uses. What
    /// this engine cannot do is materialize `SKILL.md`: that needs the skills
    /// root, which lives one layer up — the recorded operation says so instead
    /// of pretending the on-disk file moved. Requesting the current head
    /// version records a `Completed` no-op rather than writing a duplicate.
    pub fn rollback_skill_version(&mut self, skill_name: &str, version: u32) -> Result<()> {
        self.hydrate()?;
        let versions = self.store.list_skill_versions(skill_name)?;
        let target = versions
            .iter()
            .find(|v| v.version == version)
            .ok_or_else(|| {
                EvolutionError::NotFound(format!("skill '{skill_name}' version {version}"))
            })?;
        let head = versions.iter().map(|v| v.version).max().unwrap_or(version);

        let note = if head == version {
            "already at the requested version".to_string()
        } else {
            let restored = SkillVersion {
                skill_name: skill_name.to_string(),
                version: head + 1,
                content: target.content.clone(),
                created_ms: now_ms(),
                parent_version: Some(head),
                change_description: format!("recovery rollback to v{version}"),
            };
            self.store.save_skill_version(&restored)?;
            format!(
                "restored as v{} in the version table; SKILL.md materialization is not wired in this engine",
                restored.version
            )
        };

        let operation = RecoveryOperation {
            id: gen_id("recovery"),
            recovery_type: RecoveryType::SkillVersionRollback,
            target: format!("{}:{}", skill_name, version),
            from_snapshot: "skill_system".to_string(),
            reason: note,
            status: RecoveryStatus::Completed,
            started_ms: now_ms(),
            completed_ms: Some(now_ms()),
        };
        self.push_operation(operation)?;
        Ok(())
    }

    /// Get available snapshots.
    ///
    /// In-memory view: populated by [`SelfRecoveryEngine::create_snapshot`]
    /// and by the first mutating call after construction (which hydrates
    /// from the store). A freshly constructed engine that has only been
    /// read reports an empty list even if snapshots exist on disk — call
    /// [`SelfRecoveryEngine::detect_state_drift`] or
    /// [`SelfRecoveryEngine::recover_after_restart`] first to hydrate.
    pub fn get_snapshots(&self) -> &[SystemSnapshot] {
        &self.snapshots
    }

    /// Snapshots with the store hydrated first — the read a fresh process
    /// actually wants. `get_snapshots` stays the cheap in-memory view.
    pub fn list_snapshots(&mut self) -> Result<&[SystemSnapshot]> {
        self.hydrate()?;
        Ok(&self.snapshots)
    }

    /// Get recovery history.
    pub fn get_recovery_history(&self) -> &[RecoveryOperation] {
        &self.recovery_operations
    }

    /// Get failed changes.
    pub fn get_failed_changes(&self) -> &[FailedChange] {
        &self.failed_changes
    }

    /// `git rev-parse HEAD` against the attached workspace root. Any failure —
    /// no root attached, no git binary, not a repository, an unborn HEAD —
    /// yields `None`: a snapshot must not fail because the workspace is not a
    /// repo, and `None` is the honest record of "no commit to name".
    fn get_current_git_commit(&self) -> Option<String> {
        let root = self.workspace_root.as_ref()?;
        let sha = git_output(root, ["rev-parse", "HEAD"]).ok()?;
        if sha.is_empty() { None } else { Some(sha) }
    }

    /// `git rev-parse --show-toplevel` against the attached workspace root —
    /// the repository root [`SystemSnapshot::git_repo_root`] records so a later
    /// [`SelfRecoveryEngine::restore_source`] can find the repo from any cwd.
    /// Same failure posture as [`SelfRecoveryEngine::get_current_git_commit`].
    fn get_git_repo_root(&self) -> Option<String> {
        let root = self.workspace_root.as_ref()?;
        git_output(root, ["rev-parse", "--show-toplevel"])
            .ok()
            .filter(|root| !root.is_empty())
    }
}

/// `git -C <dir> <args>` returning trimmed stdout, or the trimmed stderr (or
/// spawn error) as `Err`. Used only for read-only plumbing and the detached
/// `worktree add` in [`SelfRecoveryEngine::restore_source`] — never for
/// checkout, reset, or revert.
fn git_output<I, S>(dir: &std::path::Path, args: I) -> std::result::Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("git exited with {}", output.status)
        } else {
            stderr
        })
    }
}

/// Field-by-field diff of two fingerprints. Returns one human-readable
/// string per tally that moved; an empty vec means "no drift detected".
fn diff_fingerprints(old: &StateFingerprint, new: &StateFingerprint) -> Vec<String> {
    let mut changes = Vec::new();
    let mut push = |label: &str, before: usize, after: usize| {
        if before != after {
            changes.push(format!("{label}: {before} -> {after}"));
        }
    };
    push("experiences", old.experiences, new.experiences);
    push("live_memories", old.live_memories, new.live_memories);
    push("learning_events", old.learning_events, new.learning_events);
    push(
        "self_check_events",
        old.self_check_events,
        new.self_check_events,
    );
    push("proposals.total", old.proposals.total, new.proposals.total);
    push(
        "proposals.pending",
        old.proposals.pending,
        new.proposals.pending,
    );
    push(
        "proposals.approved",
        old.proposals.approved,
        new.proposals.approved,
    );
    push(
        "proposals.rejected",
        old.proposals.rejected,
        new.proposals.rejected,
    );
    push(
        "proposals.applied",
        old.proposals.applied,
        new.proposals.applied,
    );
    push(
        "reflection_jobs.total",
        old.reflection_jobs.total,
        new.reflection_jobs.total,
    );
    push(
        "reflection_jobs.pending",
        old.reflection_jobs.pending,
        new.reflection_jobs.pending,
    );
    push(
        "reflection_jobs.running",
        old.reflection_jobs.running,
        new.reflection_jobs.running,
    );
    push(
        "reflection_jobs.done",
        old.reflection_jobs.done,
        new.reflection_jobs.done,
    );
    push(
        "reflection_jobs.failed",
        old.reflection_jobs.failed,
        new.reflection_jobs.failed,
    );

    let mut names: Vec<&String> = old
        .skill_versions
        .keys()
        .chain(new.skill_versions.keys())
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        match (old.skill_versions.get(name), new.skill_versions.get(name)) {
            (Some(before), Some(after)) if before != after => {
                changes.push(format!("skill '{name}': v{before} -> v{after}"));
            }
            (Some(before), None) => {
                changes.push(format!("skill '{name}': v{before} -> removed"));
            }
            (None, Some(after)) => {
                changes.push(format!("skill '{name}': added at v{after}"));
            }
            _ => {}
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{KnowledgeStatus, MemoryEntry, MemoryLayer};

    fn engine() -> (SelfRecoveryEngine, EvolutionStore) {
        let store = EvolutionStore::open_in_memory().unwrap();
        let engine = SelfRecoveryEngine::new(store.clone());
        (engine, store)
    }

    fn seed_memory(store: &EvolutionStore, id: &str) {
        store
            .save_memory(&MemoryEntry {
                id: id.to_string(),
                layer: MemoryLayer::Semantic,
                scope: "global".to_string(),
                key: format!("key-{id}"),
                value: "value".to_string(),
                status: KnowledgeStatus::Observed,
                confidence: 0.9,
                source_experience: None,
                provenance: "test".to_string(),
                created_ms: now_ms(),
                updated_ms: now_ms(),
                expires_ms: None,
                superseded_by: None,
            })
            .unwrap();
    }

    #[test]
    fn snapshot_captures_real_store_counts() {
        let (mut engine, store) = engine();
        seed_memory(&store, "mem-1");
        seed_memory(&store, "mem-2");

        let snapshot = engine.create_snapshot().unwrap();
        let fingerprint = snapshot.state_fingerprint.unwrap();
        assert_eq!(fingerprint.live_memories, 2);
        assert_eq!(fingerprint.experiences, 0);
        assert_eq!(snapshot.memory_state["live_entries"], 2);
    }

    #[test]
    fn snapshots_and_fingerprints_survive_a_store_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evolution.db");
        let snapshot_id;

        {
            let store = EvolutionStore::open(&path).unwrap();
            let mut engine = SelfRecoveryEngine::new(store);
            let snapshot = engine.create_snapshot().unwrap();
            snapshot_id = snapshot.id.clone();
        }

        let store = EvolutionStore::open(&path).unwrap();
        let mut engine = SelfRecoveryEngine::new(store);
        assert!(engine.get_snapshots().is_empty(), "not hydrated yet");
        let drift = engine.detect_state_drift().unwrap();
        assert!(drift.is_none(), "identical store: no drift");
        assert_eq!(engine.get_snapshots().len(), 1);
        assert_eq!(engine.get_snapshots()[0].id, snapshot_id);
        assert!(engine.get_snapshots()[0].state_fingerprint.is_some());
    }

    #[test]
    fn drift_is_detected_when_state_changes_while_away() {
        let (mut engine, store) = engine();
        engine.create_snapshot().unwrap();

        // Simulate "state changed while away": new rows land after the
        // snapshot, then a fresh engine instance diffs against it.
        seed_memory(&store, "mem-new");
        store
            .save_skill_version(&crate::types::SkillVersion {
                skill_name: "demo".to_string(),
                version: 3,
                content: "# demo".to_string(),
                created_ms: now_ms(),
                parent_version: Some(2),
                change_description: "post-snapshot change".to_string(),
            })
            .unwrap();

        let mut restarted = SelfRecoveryEngine::new(store);
        let drift = restarted.detect_state_drift().unwrap().unwrap();
        assert!(drift.changes.iter().any(|c| c == "live_memories: 0 -> 1"));
        assert!(
            drift
                .changes
                .iter()
                .any(|c| c == "skill 'demo': added at v3")
        );

        // recover_after_restart surfaces the same report.
        let ops = restarted.recover_after_restart().unwrap();
        assert!(ops.is_empty(), "no in-session failed changes to roll back");
        let report = restarted.last_drift_report().unwrap();
        assert_eq!(report.changes.len(), drift.changes.len());
    }

    #[test]
    fn no_drift_when_nothing_changed() {
        let (mut engine, store) = engine();
        engine.create_snapshot().unwrap();
        let mut restarted = SelfRecoveryEngine::new(store);
        assert!(restarted.detect_state_drift().unwrap().is_none());
    }

    #[test]
    fn drift_is_none_without_any_snapshot() {
        let (mut engine, _) = engine();
        assert!(engine.detect_state_drift().unwrap().is_none());
    }

    #[test]
    fn recovery_operations_survive_a_store_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evolution.db");
        let operation_id;

        {
            let store = EvolutionStore::open(&path).unwrap();
            let mut engine = SelfRecoveryEngine::new(store);
            engine.create_snapshot().unwrap();
            operation_id = engine.rollback_change("change-1").unwrap().id;
        }

        let store = EvolutionStore::open(&path).unwrap();
        let mut engine = SelfRecoveryEngine::new(store);
        assert!(engine.get_recovery_history().is_empty(), "not hydrated yet");
        let operations = engine.recover_after_restart().unwrap();
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].id, operation_id);
        assert_eq!(operations[0].status, RecoveryStatus::Pending);
        assert_eq!(engine.get_recovery_history().len(), 1);
    }

    #[test]
    fn failed_changes_survive_a_store_reopen_and_queue_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evolution.db");
        let failed_id;

        {
            let store = EvolutionStore::open(&path).unwrap();
            let mut engine = SelfRecoveryEngine::new(store);
            engine.create_snapshot().unwrap();
            failed_id = engine
                .detect_failed_change("change-2", "boom", true)
                .unwrap()
                .id;
        }

        let store = EvolutionStore::open(&path).unwrap();
        let mut engine = SelfRecoveryEngine::new(store);
        assert!(engine.get_failed_changes().is_empty(), "not hydrated yet");
        let operations = engine.recover_after_restart().unwrap();
        assert_eq!(engine.get_failed_changes().len(), 1);
        assert_eq!(engine.get_failed_changes()[0].id, failed_id);
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].target, "change-2");
        assert_eq!(operations[0].status, RecoveryStatus::Pending);
    }

    #[test]
    fn resumed_operation_status_survives_a_store_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evolution.db");
        let operation_id;

        {
            let store = EvolutionStore::open(&path).unwrap();
            let mut engine = SelfRecoveryEngine::new(store);
            engine.create_snapshot().unwrap();
            operation_id = engine.rollback_change("change-3").unwrap().id;
            engine.resume_interrupted_operation(&operation_id).unwrap();
        }

        let store = EvolutionStore::open(&path).unwrap();
        let mut engine = SelfRecoveryEngine::new(store);
        let operations = engine.recover_after_restart().unwrap();
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].id, operation_id);
        assert_eq!(operations[0].status, RecoveryStatus::InProgress);
    }

    #[test]
    fn a_fresh_store_recovers_no_operations() {
        let (mut engine, _) = engine();
        assert!(engine.get_failed_changes().is_empty());
        assert!(engine.recover_after_restart().unwrap().is_empty());
        assert!(engine.get_recovery_history().is_empty());
    }

    #[test]
    fn skill_rollback_restores_content_as_a_new_head_version() {
        let (mut engine, store) = engine();
        for (version, body) in [(1u32, "v1 body"), (2, "v2 body")] {
            store
                .save_skill_version(&crate::types::SkillVersion {
                    skill_name: "demo".to_string(),
                    version,
                    content: body.to_string(),
                    created_ms: now_ms(),
                    parent_version: version.checked_sub(1),
                    change_description: format!("seed v{version}"),
                })
                .unwrap();
        }

        engine.rollback_skill_version("demo", 1).unwrap();

        let versions = store.list_skill_versions("demo").unwrap();
        assert_eq!(versions.len(), 3);
        let head = versions.iter().max_by_key(|v| v.version).unwrap();
        assert_eq!(head.version, 3);
        assert_eq!(head.content, "v1 body");
        assert_eq!(head.parent_version, Some(2));

        let ops = engine.get_recovery_history();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].status, RecoveryStatus::Completed);
        assert!(ops[0].reason.contains("restored as v3"));
    }

    #[test]
    fn skill_rollback_to_head_is_a_completed_noop() {
        let (mut engine, store) = engine();
        store
            .save_skill_version(&crate::types::SkillVersion {
                skill_name: "demo".to_string(),
                version: 1,
                content: "only".to_string(),
                created_ms: now_ms(),
                parent_version: None,
                change_description: "seed".to_string(),
            })
            .unwrap();

        engine.rollback_skill_version("demo", 1).unwrap();
        assert_eq!(store.list_skill_versions("demo").unwrap().len(), 1);
        assert_eq!(
            engine.get_recovery_history()[0].status,
            RecoveryStatus::Completed
        );
    }

    #[test]
    fn skill_rollback_of_an_unrecorded_version_fails() {
        let (mut engine, _) = engine();
        assert!(engine.rollback_skill_version("demo", 1).is_err());
        assert!(engine.get_recovery_history().is_empty());
    }

    #[test]
    fn snapshot_records_the_live_memory_rows_themselves() {
        let (mut engine, store) = engine();
        seed_memory(&store, "mem-1");
        seed_memory(&store, "mem-2");

        let snapshot = engine.create_snapshot().unwrap();
        let live = snapshot.memory_state["live_memory"]
            .as_array()
            .expect("live_memory is an array");
        assert_eq!(live.len(), 2);
        assert_eq!(snapshot.memory_state["live_entries"], 2);
    }

    #[test]
    fn memory_restore_rewrites_the_live_set_to_the_snapshot() {
        let (mut engine, store) = engine();
        seed_memory(&store, "mem-a");
        let snapshot = engine.create_snapshot().unwrap();
        let snapshot_id = snapshot.id.clone();

        // Post-snapshot drift: mem-a is forgotten outright and mem-b learned.
        assert!(store.delete_memory("mem-a").unwrap());
        seed_memory(&store, "mem-b");
        assert_eq!(store.list_memory(None).unwrap().len(), 1);

        let op = engine.restore_memory_state(&snapshot_id).unwrap();
        assert_eq!(op.recovery_type, RecoveryType::MemoryStateRestoration);
        assert_eq!(op.status, RecoveryStatus::Completed);
        assert!(op.reason.contains("1 recorded entries"));
        assert!(op.reason.contains("1 post-snapshot live entries deleted"));
        assert!(engine.verify_recovery(&op.id).unwrap());

        // mem-a is back from the recorded payload; mem-b is gone.
        let live = store.list_memory(None).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].id, "mem-a");
        assert!(store.get_memory("mem-b").unwrap().is_none());
    }

    #[test]
    fn memory_restore_resurrects_a_superseded_entry_and_retires_its_replacement() {
        let (mut engine, store) = engine();
        let memory = crate::memory::LayeredMemory::new(store.clone());
        let first = memory
            .remember(
                MemoryLayer::Semantic,
                "global",
                "pref",
                "v1",
                KnowledgeStatus::Observed,
                0.5,
                None,
                "test",
            )
            .unwrap();
        let snapshot = engine.create_snapshot().unwrap();
        let snapshot_id = snapshot.id.clone();

        // A stronger re-assertion supersedes `first` with a new live row.
        let second = memory
            .remember(
                MemoryLayer::Semantic,
                "global",
                "pref",
                "v2",
                KnowledgeStatus::Observed,
                0.9,
                None,
                "test",
            )
            .unwrap();
        assert_ne!(first.id, second.id);
        assert!(
            store
                .get_memory(&first.id)
                .unwrap()
                .unwrap()
                .is_superseded()
        );

        engine.restore_memory_state(&snapshot_id).unwrap();

        let live = memory.list(None).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].id, first.id);
        assert_eq!(live[0].value, "v1");
        assert!(store.get_memory(&second.id).unwrap().is_none());
    }

    #[test]
    fn memory_restore_twice_is_an_idempotent_completed_noop() {
        let (mut engine, store) = engine();
        seed_memory(&store, "mem-a");
        let snapshot = engine.create_snapshot().unwrap();
        let snapshot_id = snapshot.id.clone();

        engine.restore_memory_state(&snapshot_id).unwrap();
        let second = engine.restore_memory_state(&snapshot_id).unwrap();
        assert_eq!(second.status, RecoveryStatus::Completed);
        assert!(
            second
                .reason
                .contains("0 post-snapshot live entries deleted")
        );
        assert_eq!(store.list_memory(None).unwrap().len(), 1);
    }

    #[test]
    fn memory_restore_of_a_pre_capture_snapshot_records_precise_pending() {
        let (mut engine, store) = engine();
        seed_memory(&store, "mem-a");
        // A snapshot payload shaped like the pre-capture ones: tally count
        // only, no `live_memory` rows.
        let legacy = SystemSnapshot {
            id: "snapshot-legacy".to_string(),
            timestamp_ms: now_ms(),
            configuration: serde_json::json!({}),
            skills_version: std::collections::HashMap::new(),
            git_commit: None,
            git_repo_root: None,
            memory_state: serde_json::json!({ "live_entries": 1 }),
            state_fingerprint: None,
        };
        store
            .save_engine_record(
                SNAPSHOT_NAMESPACE,
                &legacy.id,
                &to_json_value(&legacy).unwrap(),
            )
            .unwrap();

        let op = engine.restore_memory_state("snapshot-legacy").unwrap();
        assert_eq!(op.status, RecoveryStatus::Pending);
        assert_eq!(op.recovery_type, RecoveryType::MemoryStateRestoration);
        assert!(op.reason.contains("predates memory-entry capture"));
        // Nothing was restored: the live set is untouched.
        assert_eq!(store.list_memory(None).unwrap().len(), 1);
    }

    #[test]
    fn memory_restore_of_an_unknown_snapshot_fails_and_records_nothing() {
        let (mut engine, _) = engine();
        assert!(engine.restore_memory_state("snapshot-nope").is_err());
        assert!(engine.get_recovery_history().is_empty());
    }

    #[test]
    fn source_restore_records_pending_with_the_missing_piece_named() {
        let (mut engine, _) = engine();
        let snapshot = engine.create_snapshot().unwrap();
        assert!(snapshot.git_commit.is_none());

        let op = engine.restore_source(&snapshot.id).unwrap();
        assert_eq!(op.recovery_type, RecoveryType::SourceCodeRollback);
        assert_eq!(op.status, RecoveryStatus::Pending);
        assert!(op.reason.contains("no git commit"));
        assert!(op.reason.contains("no workspace repository"));
        assert!(!engine.verify_recovery(&op.id).unwrap());
    }

    #[test]
    fn source_restore_of_an_unknown_snapshot_fails() {
        let (mut engine, _) = engine();
        assert!(engine.restore_source("snapshot-nope").is_err());
        assert!(engine.get_recovery_history().is_empty());
    }

    /// A minimal host surface: a key→value map, one writable prefix, and an
    /// enumerable key list — the shape `create_snapshot` needs to capture
    /// real config state.
    struct FakeSurface {
        values: std::sync::Mutex<HashMap<String, String>>,
        writable_prefix: &'static str,
        keys: Vec<String>,
    }

    impl FakeSurface {
        fn new(writable_prefix: &'static str, keys: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                values: std::sync::Mutex::new(HashMap::new()),
                writable_prefix,
                keys: keys.iter().map(|k| k.to_string()).collect(),
            })
        }

        fn with_value(self: &Arc<Self>, key: &str, value: &str) -> Arc<Self> {
            self.values
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            self.clone()
        }

        fn get(&self, key: &str) -> Option<String> {
            self.values.lock().unwrap().get(key).cloned()
        }
    }

    impl crate::self_config::ConfigSurface for FakeSurface {
        fn read(&self, key: &str) -> Option<String> {
            self.get(key)
        }

        fn write(&self, key: &str, value: &str) -> std::result::Result<(), String> {
            if !self.writable(key) {
                return Err(format!("`{key}` is not writable"));
            }
            self.values
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn writable(&self, key: &str) -> bool {
            key.starts_with(self.writable_prefix)
        }

        fn keys(&self) -> Vec<String> {
            self.keys.clone()
        }
    }

    #[test]
    fn config_rollback_without_a_surface_or_record_records_an_honest_pending() {
        let (mut engine, _) = engine();
        engine.create_snapshot().unwrap();

        let op = engine.rollback_change("change-x").unwrap();
        assert_eq!(op.status, RecoveryStatus::Pending);
        assert!(op.reason.contains("no configuration change change-x"));

        let snapshot_id = engine.get_snapshots()[0].id.clone();
        let manual = engine.restore_configuration(&snapshot_id).unwrap();
        assert_eq!(manual.status, RecoveryStatus::Pending);
        assert!(manual.reason.contains("no configuration key/value state"));
    }

    #[test]
    fn snapshot_captures_live_config_values_and_restore_writes_them_back() {
        let (mut engine, _) = engine();
        let surface = FakeSurface::new("context:", &["context:memory_budget_tokens"])
            .with_value("context:memory_budget_tokens", "2000");
        engine.attach_surface(surface.clone());

        let snapshot = engine.create_snapshot().unwrap();
        assert_eq!(
            snapshot.configuration["config_values"]["context:memory_budget_tokens"],
            "2000"
        );

        // Drift: the live value moves after the snapshot.
        surface
            .write("context:memory_budget_tokens", "9000")
            .unwrap();

        let op = engine.restore_configuration(&snapshot.id).unwrap();
        assert_eq!(op.status, RecoveryStatus::Completed);
        assert_eq!(
            surface.get("context:memory_budget_tokens").as_deref(),
            Some("2000")
        );
    }

    #[test]
    fn restore_configuration_without_a_surface_stays_pending() {
        let (mut engine, store) = engine();
        // A snapshot that DID capture values, written by an engine that had
        // a surface; the restore is attempted by one that does not.
        let surface = FakeSurface::new("context:", &["context:memory_budget_tokens"])
            .with_value("context:memory_budget_tokens", "2000");
        let sid = {
            let mut capturing = SelfRecoveryEngine::new(store.clone());
            capturing.attach_surface(surface);
            capturing.create_snapshot().unwrap().id
        };

        let op = engine.restore_configuration(&sid).unwrap();
        assert_eq!(op.status, RecoveryStatus::Pending);
        assert!(op.reason.contains("no ConfigSurface is attached"));
    }

    #[test]
    fn rollback_change_restores_an_applied_config_change_for_real() {
        let (mut engine, _) = engine();
        let surface = FakeSurface::new("context:", &["context:memory_budget_tokens"])
            .with_value("context:memory_budget_tokens", "2000");
        engine.attach_surface(surface.clone());
        engine.create_snapshot().unwrap();

        let change = engine
            .config
            .record_target_change(
                crate::self_config::ConfigTarget::Context("memory_budget_tokens".to_string()),
                "9000",
                "test drift",
            )
            .unwrap();
        engine.config.apply_change(&change.id).unwrap();
        assert_eq!(
            surface.get("context:memory_budget_tokens").as_deref(),
            Some("9000")
        );

        let op = engine.rollback_change(&change.id).unwrap();
        assert_eq!(op.status, RecoveryStatus::Completed);
        assert_eq!(
            surface.get("context:memory_budget_tokens").as_deref(),
            Some("2000")
        );
    }

    #[test]
    fn rollback_change_of_an_unapplied_intent_stays_pending() {
        let (mut engine, _) = engine();
        let surface = FakeSurface::new("context:", &["context:memory_budget_tokens"]);
        engine.attach_surface(surface);
        engine.create_snapshot().unwrap();

        let change = engine
            .config
            .record_target_change(
                crate::self_config::ConfigTarget::Context("memory_budget_tokens".to_string()),
                "9000",
                "never applied",
            )
            .unwrap();

        let op = engine.rollback_change(&change.id).unwrap();
        assert_eq!(op.status, RecoveryStatus::Pending);
        assert!(op.reason.contains("never applied"));
    }

    /// `git init` + one commit in a tempdir; `None` when git is unavailable
    /// so the capture assertions skip rather than fail.
    fn git_repo() -> Option<tempfile::TempDir> {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .ok()
                .filter(|o| o.status.success())
        };
        run(&["init", "-q"])?;
        run(&["config", "user.email", "test@example.com"])?;
        run(&["config", "user.name", "test"])?;
        std::fs::write(dir.path().join("file.txt"), "content").unwrap();
        run(&["add", "file.txt"])?;
        run(&["commit", "-qm", "init"])?;
        Some(dir)
    }

    #[test]
    fn snapshot_captures_git_head_and_repo_root_when_a_workspace_root_is_attached() {
        let Some(repo) = git_repo() else {
            return; // git unavailable in this environment
        };
        let (mut engine, _) = engine();
        engine.attach_workspace_root(repo.path().to_path_buf());

        let snapshot = engine.create_snapshot().unwrap();
        let sha = snapshot.git_commit.expect("HEAD captured");
        assert_eq!(sha.len(), 40);
        assert_eq!(
            snapshot.git_repo_root.as_deref(),
            Some(repo.path().canonicalize().unwrap().to_str().unwrap())
        );
    }

    #[test]
    fn source_restore_creates_a_detached_worktree_without_touching_the_live_tree() {
        let Some(repo) = git_repo() else {
            return; // git unavailable in this environment
        };
        let repo_path = repo.path().to_path_buf();
        let (mut engine, _) = engine();
        engine.attach_workspace_root(repo_path.clone());

        let snapshot = engine.create_snapshot().unwrap();
        let sha = snapshot.git_commit.clone().unwrap();

        // Move HEAD forward: the live tree now differs from the snapshot.
        std::fs::write(repo_path.join("file.txt"), "v2 content").unwrap();
        let commit_v2 = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo_path)
                .output()
                .unwrap()
        };
        assert!(commit_v2(&["add", "file.txt"]).status.success());
        assert!(commit_v2(&["commit", "-qm", "v2"]).status.success());
        assert_eq!(
            std::fs::read_to_string(repo_path.join("file.txt")).unwrap(),
            "v2 content"
        );

        let op = engine.restore_source(&snapshot.id).unwrap();
        assert_eq!(op.recovery_type, RecoveryType::SourceCodeRollback);
        assert_eq!(op.status, RecoveryStatus::Completed, "{}", op.reason);
        assert!(op.reason.contains(&sha), "{}", op.reason);
        assert!(engine.verify_recovery(&op.id).unwrap());

        // The worktree path is deterministic from the operation id.
        let worktree = std::env::temp_dir().join(format!("vikram-source-restore-{}", op.id));
        assert!(op.reason.contains(&worktree.display().to_string()));
        assert_eq!(
            std::fs::read_to_string(worktree.join("file.txt")).unwrap(),
            "content"
        );
        let head = std::process::Command::new("git")
            .args(["-C"])
            .arg(&worktree)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(head.stdout).unwrap().trim(), sha);

        // The live tree still has the newer commit's content.
        assert_eq!(
            std::fs::read_to_string(repo_path.join("file.txt")).unwrap(),
            "v2 content"
        );

        // Cleanup: detach the worktree registration, then drop the temp repo.
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_path)
            .args(["worktree", "remove", "--force"])
            .arg(&worktree)
            .output();
        let _ = std::fs::remove_dir_all(&worktree);
    }

    #[test]
    fn source_restore_of_a_legacy_snapshot_without_repo_root_stays_pending() {
        let Some(repo) = git_repo() else {
            return; // git unavailable in this environment
        };
        let (mut engine, store) = engine();
        // A snapshot shaped like the pre-repo-root ones: a real SHA but no
        // recorded toplevel, and no workspace root attached to fall back to.
        let legacy = SystemSnapshot {
            id: "snapshot-legacy-src".to_string(),
            timestamp_ms: now_ms(),
            configuration: serde_json::json!({}),
            skills_version: std::collections::HashMap::new(),
            git_commit: Some("a".repeat(40)),
            git_repo_root: None,
            memory_state: serde_json::json!({}),
            state_fingerprint: None,
        };
        store
            .save_engine_record(
                SNAPSHOT_NAMESPACE,
                &legacy.id,
                &to_json_value(&legacy).unwrap(),
            )
            .unwrap();
        let _ = repo; // repo exists only to keep the fixture honest

        let op = engine.restore_source("snapshot-legacy-src").unwrap();
        assert_eq!(op.status, RecoveryStatus::Pending);
        assert!(op.reason.contains("no repository root"), "{}", op.reason);
    }

    #[test]
    fn source_restore_with_an_unresolvable_commit_records_failed() {
        let Some(repo) = git_repo() else {
            return; // git unavailable in this environment
        };
        let (mut engine, store) = engine();
        // A recorded SHA that does not exist in the repo: worktree add must
        // fail honestly rather than pretend.
        let bogus = SystemSnapshot {
            id: "snapshot-bogus".to_string(),
            timestamp_ms: now_ms(),
            configuration: serde_json::json!({}),
            skills_version: std::collections::HashMap::new(),
            git_commit: Some("0".repeat(40)),
            git_repo_root: Some(repo.path().to_string_lossy().to_string()),
            memory_state: serde_json::json!({}),
            state_fingerprint: None,
        };
        store
            .save_engine_record(
                SNAPSHOT_NAMESPACE,
                &bogus.id,
                &to_json_value(&bogus).unwrap(),
            )
            .unwrap();

        let op = engine.restore_source("snapshot-bogus").unwrap();
        assert_eq!(op.status, RecoveryStatus::Failed, "{}", op.reason);
        assert!(op.reason.contains("worktree add"), "{}", op.reason);
        assert!(op.reason.contains("live working tree was not touched"));
        // Nothing was left behind for git to trip over next time.
        let worktree = std::env::temp_dir().join(format!("vikram-source-restore-{}", op.id));
        assert!(!worktree.exists());
    }

    #[test]
    fn snapshot_git_commit_is_none_for_a_non_repo_root() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut engine, _) = engine();
        engine.attach_workspace_root(tmp.path().to_path_buf());
        let snapshot = engine.create_snapshot().unwrap();
        assert!(snapshot.git_commit.is_none());
    }
}
