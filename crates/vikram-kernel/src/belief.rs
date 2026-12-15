//! Lock-free readable, serialized-writer runtime belief snapshots.

use crate::protocol::TurnOutcome;
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const MAX_RECENT_OUTCOMES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Idle,
    Running,
    WaitingApproval,
    Suspended,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAwakeable {
    pub awakeable_id: String,
    pub session_id: String,
    pub label: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeSummary {
    pub session_id: String,
    pub epoch: u64,
    pub outcome: TurnOutcome,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBelief {
    pub session_id: String,
    pub epoch: u64,
    pub state: SessionState,
    pub active_step: u32,
    pub active_tools: Vec<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeliefSnapshot {
    pub version: u64,
    pub active_sessions: HashMap<String, SessionBelief>,
    pub pending_awakeables: Vec<PendingAwakeable>,
    pub recent_outcomes: Vec<OutcomeSummary>,
}

impl BeliefSnapshot {
    pub fn push_outcome(&mut self, summary: OutcomeSummary) {
        self.recent_outcomes.push(summary);
        cap_outcomes(&mut self.recent_outcomes);
    }
}

fn cap_outcomes(outcomes: &mut Vec<OutcomeSummary>) {
    if outcomes.len() > MAX_RECENT_OUTCOMES {
        let excess = outcomes.len() - MAX_RECENT_OUTCOMES;
        outcomes.drain(..excess);
    }
}

#[derive(Clone, Debug)]
pub struct SharedBeliefStore {
    snapshot: Arc<ArcSwap<BeliefSnapshot>>,
    writer: Arc<Mutex<()>>,
}

impl Default for SharedBeliefStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedBeliefStore {
    pub fn new() -> Self {
        Self::from_snapshot(BeliefSnapshot::default())
    }

    pub fn from_snapshot(snapshot: BeliefSnapshot) -> Self {
        Self {
            snapshot: Arc::new(ArcSwap::from_pointee(snapshot)),
            writer: Arc::new(Mutex::new(())),
        }
    }

    /// Lock-free snapshot read.
    pub fn load(&self) -> Arc<BeliefSnapshot> {
        self.snapshot.load_full()
    }

    /// Serialized atomic update; bumps `version` and swaps in the new snapshot.
    pub fn update(&self, f: impl FnOnce(&mut BeliefSnapshot)) -> u64 {
        let _guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.snapshot.load();
        let mut next = (**current).clone();
        f(&mut next);
        cap_outcomes(&mut next.recent_outcomes);
        next.version = current.version.saturating_add(1);
        let version = next.version;
        self.snapshot.store(Arc::new(next));
        version
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn shared_belief_store_supports_lock_free_reads_and_versioned_updates() {
        let store = SharedBeliefStore::new();
        assert_eq!(store.load().version, 0);

        let v1 = store.update(|snap| {
            snap.active_sessions.insert(
                "ses-1".into(),
                SessionBelief {
                    session_id: "ses-1".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 2,
                    active_tools: vec!["fs.read".into()],
                    summary: Some("reading".into()),
                },
            );
        });
        assert_eq!(v1, 1);

        let snap1 = store.load();
        assert_eq!(snap1.version, 1);
        assert_eq!(snap1.active_sessions["ses-1"].active_step, 2);

        // Concurrent writers serialize cleanly and monotonically bump version.
        let mut handles = Vec::new();
        for i in 0..8u64 {
            let s = store.clone();
            handles.push(thread::spawn(move || {
                for j in 0..10u64 {
                    s.update(|snap| {
                        snap.push_outcome(OutcomeSummary {
                            session_id: format!("ses-{i}"),
                            epoch: j,
                            outcome: TurnOutcome::Completed,
                            ts_ms: i * 100 + j,
                        });
                    });
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let final_snap = store.load();
        assert_eq!(final_snap.version, 1 + 80);
        assert_eq!(final_snap.recent_outcomes.len(), MAX_RECENT_OUTCOMES);
        // Earlier snapshot taken before concurrent updates remains untouched.
        assert_eq!(snap1.version, 1);
    }
}
