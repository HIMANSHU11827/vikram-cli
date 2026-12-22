//! Plane 1 `<200ms` System 1 "Talker" engine for lock-free belief queries,
//! non-blocking Plane 2 dispatch, and instant barge-in flushing.

use crate::{BargeInController, PresenceError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    BeliefSnapshot, DeliveryMode, Op, SessionState, SharedBeliefStore, Submission, now_ms,
};
use vikram_memory::BiTemporalStore;

/// Operational state of the Plane 1 System 1 Talker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TalkerState {
    #[default]
    Idle,
    Listening,
    FastDispatch,
    Speaking,
    Flushing,
}

impl TalkerState {
    fn to_u8(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Listening => 1,
            Self::FastDispatch => 2,
            Self::Speaking => 3,
            Self::Flushing => 4,
        }
    }

    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Idle,
            1 => Self::Listening,
            2 => Self::FastDispatch,
            3 => Self::Speaking,
            4 => Self::Flushing,
            _ => Self::Idle,
        }
    }
}

/// Immediate response returned by the System 1 Talker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TalkerResponse {
    pub text: String,
    pub elapsed_us: u64,
    pub delegated_epoch: Option<u64>,
    pub state: TalkerState,
}

/// Plane 1 `<200ms` conversational front-end backed by lock-free `SharedBeliefStore`
/// reads, optional `BiTemporalStore` memory lookup, and non-blocking `Submission`
/// dispatch to Plane 2.
#[derive(Debug)]
pub struct TalkerEngine {
    belief_store: SharedBeliefStore,
    memory: Option<Arc<BiTemporalStore>>,
    submission_tx: mpsc::Sender<Submission>,
    epoch: AtomicU64,
    session_epochs: Mutex<HashMap<String, u64>>,
    state: AtomicU8,
    active_speech_cancel: Mutex<Option<CancellationToken>>,
    pub barge_in: BargeInController,
    barge_in_epoch: AtomicU64,
}

impl TalkerEngine {
    pub fn new(
        belief_store: SharedBeliefStore,
        memory: Option<Arc<BiTemporalStore>>,
        submission_tx: mpsc::Sender<Submission>,
    ) -> Self {
        Self {
            belief_store,
            memory,
            submission_tx,
            epoch: AtomicU64::new(0),
            session_epochs: Mutex::new(HashMap::new()),
            state: AtomicU8::new(TalkerState::Idle.to_u8()),
            active_speech_cancel: Mutex::new(None),
            barge_in: BargeInController::new(),
            barge_in_epoch: AtomicU64::new(0),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub fn barge_in_epoch(&self) -> u64 {
        self.barge_in_epoch.load(Ordering::Acquire)
    }

    /// Return the current epoch for `session_id`, synchronized with `SharedBeliefStore`.
    pub fn session_epoch(&self, session_id: &str) -> u64 {
        let belief_epoch = self
            .belief_store
            .load()
            .active_sessions
            .get(session_id)
            .map(|s| s.epoch)
            .unwrap_or(0);
        let guard = self
            .session_epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .max(belief_epoch)
    }

    fn next_epoch_for_session(&self, session_id: &str) -> u64 {
        let belief_epoch = self
            .belief_store
            .load()
            .active_sessions
            .get(session_id)
            .map(|s| s.epoch)
            .unwrap_or(0);
        let mut guard = self
            .session_epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let current = guard
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .max(belief_epoch);
        let next = current.saturating_add(1);
        guard.insert(session_id.to_owned(), next);
        self.epoch.store(next, Ordering::Release);
        next
    }

    pub fn state(&self) -> TalkerState {
        TalkerState::from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn set_state(&self, state: TalkerState) {
        self.state.store(state.to_u8(), Ordering::Release);
    }

    /// Attach a `CancellationToken` representing currently playing TTS/speech output.
    pub fn register_speech_token(&self, token: CancellationToken) {
        let mut guard = self
            .active_speech_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(token);
        self.set_state(TalkerState::Speaking);
    }

    /// Clear any active speech token once speech finishes normally.
    pub fn finish_speech(&self) {
        let mut guard = self
            .active_speech_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
        if self.state() == TalkerState::Speaking {
            self.set_state(TalkerState::Idle);
        }
    }

    /// Handle a user utterance in System 1 (`<200ms`):
    /// - Status queries read `SharedBeliefStore` lock-free in `<1ms` without touching Plane 2.
    /// - Memory queries (when `BiTemporalStore` is attached) answer from bi-temporal facts if found.
    /// - Engineering/task utterances emit an async `Op::UserPrompt` (`Steer`) non-blockingly and
    ///   return an immediate grounded acknowledgment.
    pub async fn handle_utterance(&self, session_id: &str, text: &str) -> Result<TalkerResponse> {
        let started = Instant::now();
        if session_id.trim().is_empty() {
            return Err(PresenceError::InvalidInput(
                "session_id must not be empty".to_owned(),
            ));
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(PresenceError::InvalidInput(
                "utterance text must not be empty".to_owned(),
            ));
        }

        if is_status_query(trimmed) {
            let belief = self.belief_store.load();
            let reply = format_belief_status(&belief);
            self.set_state(TalkerState::Speaking);
            let elapsed_us = started.elapsed().as_micros() as u64;
            tracing::debug!(
                session_id = %session_id,
                elapsed_us,
                version = belief.version,
                "talker answered status query lock-free"
            );
            return Ok(TalkerResponse {
                text: reply,
                elapsed_us,
                delegated_epoch: None,
                state: TalkerState::Speaking,
            });
        }

        if is_memory_query(trimmed)
            && let Some(ref kg) = self.memory
        {
            let facts = kg.query_at(trimmed, now_ms(), 3).await?;
            if !facts.is_empty() {
                let formatted = facts
                    .iter()
                    .map(|f| format!("{} {} {}", f.subject, f.predicate, f.object))
                    .collect::<Vec<_>>()
                    .join("; ");
                self.set_state(TalkerState::Speaking);
                let elapsed_us = started.elapsed().as_micros() as u64;
                return Ok(TalkerResponse {
                    text: format!("From memory: {formatted}."),
                    elapsed_us,
                    delegated_epoch: None,
                    state: TalkerState::Speaking,
                });
            }
        }

        let epoch = self.next_epoch_for_session(session_id);
        self.set_state(TalkerState::FastDispatch);

        let submission = Submission {
            id: format!("sub-talker-{epoch}-{}", now_ms()),
            session_id: session_id.to_owned(),
            epoch,
            lease: None,
            op: Op::UserPrompt {
                text: trimmed.to_owned(),
                delivery: DeliveryMode::Steer,
            },
        };

        self.submission_tx
            .try_send(submission)
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => PresenceError::DispatchQueueFull,
                mpsc::error::TrySendError::Closed(_) => PresenceError::CoordinatorClosed,
            })?;

        let belief = self.belief_store.load();
        let ack = format_fast_dispatch_ack(session_id, epoch, &belief);
        let elapsed_us = started.elapsed().as_micros() as u64;
        tracing::debug!(
            session_id = %session_id,
            epoch,
            elapsed_us,
            "talker fast-dispatched utterance to plane 2"
        );

        Ok(TalkerResponse {
            text: ack,
            elapsed_us,
            delegated_epoch: Some(epoch),
            state: TalkerState::FastDispatch,
        })
    }

    /// Immediately interrupt active speech, bump the epoch, and dispatch `Op::Interrupt`
    /// to Plane 2 without blocking.
    pub fn barge_in(&self, session_id: &str) -> Result<u64> {
        if session_id.trim().is_empty() {
            return Err(PresenceError::InvalidInput(
                "session_id must not be empty".to_owned(),
            ));
        }

        self.set_state(TalkerState::Flushing);
        {
            let mut guard = self
                .active_speech_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(token) = guard.take() {
                token.cancel();
            }
        }

        let new_epoch = self.next_epoch_for_session(session_id);
        self.barge_in.set_epoch(new_epoch);
        self.barge_in_epoch.store(new_epoch, Ordering::Release);
        let submission = Submission {
            id: format!("sub-barge-{new_epoch}-{}", now_ms()),
            session_id: session_id.to_owned(),
            epoch: new_epoch,
            lease: None,
            op: Op::Interrupt,
        };

        self.submission_tx
            .try_send(submission)
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => PresenceError::DispatchQueueFull,
                mpsc::error::TrySendError::Closed(_) => PresenceError::CoordinatorClosed,
            })?;

        tracing::info!(
            session_id = %session_id,
            new_epoch,
            "talker executed barge-in flush and dispatched Op::Interrupt"
        );
        Ok(new_epoch)
    }
}

fn normalize_intent_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
        .trim_end_matches(['?', '.', '!', ','])
        .trim()
        .to_owned()
}

fn contains_engineering_verb(normalized: &str) -> bool {
    const ENGINEERING_VERBS: &[&str] = &[
        "fix",
        "add",
        "refactor",
        "implement",
        "edit",
        "write",
        "debug",
        "create",
        "update",
    ];
    normalized
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| ENGINEERING_VERBS.contains(&word))
}

fn matches_anchored_prefix(normalized: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|prefix| {
        normalized == *prefix
            || normalized
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn is_status_query(text: &str) -> bool {
    let normalized = normalize_intent_text(text);
    if normalized.is_empty()
        || contains_engineering_verb(&normalized)
        || normalized.contains("status code")
    {
        return false;
    }

    const EXACT: &[&str] = &[
        "status",
        "/status",
        "workers",
        "/workers",
        "hives",
        "/hives",
        "worker status",
        "hive status",
        "session status",
        "check status",
        "check the status",
        "show status",
        "show the status",
        "what's the status",
        "whats the status",
        "what is the status",
    ];
    const PREFIXES: &[&str] = &[
        "check status of",
        "check the status of",
        "what's the status of",
        "whats the status of",
        "what is the status of",
        "what's the status on",
        "whats the status on",
        "what is the status on",
        "what's the status right now",
        "what is the status right now",
        "what are the workers doing",
        "what are workers doing",
        "what is the hive doing",
        "what are the hives doing",
        "what is the worker doing",
        "how are the workers",
        "how is the hive",
        "how are the hives",
        "how are the sessions",
        "are any workers",
        "are the workers",
        "any active workers",
        "any active sessions",
        "tell me the status",
        "give me the status",
    ];

    EXACT.contains(&normalized.as_str()) || matches_anchored_prefix(&normalized, PREFIXES)
}

fn is_memory_query(text: &str) -> bool {
    let normalized = normalize_intent_text(text);
    if normalized.is_empty() || contains_engineering_verb(&normalized) {
        return false;
    }

    const EXACT: &[&str] = &["/memory", "/recall", "check memory", "recall from memory"];
    const PREFIXES: &[&str] = &[
        "do you remember",
        "can you remember",
        "recall from memory",
        "what do you remember",
        "what did i",
        "what was my preference",
        "what is my preference",
        "what are my preferences",
    ];

    EXACT.contains(&normalized.as_str()) || matches_anchored_prefix(&normalized, PREFIXES)
}

fn format_belief_status(belief: &BeliefSnapshot) -> String {
    if belief.active_sessions.is_empty() && belief.pending_awakeables.is_empty() {
        return match belief.recent_outcomes.last() {
            Some(last) => format!(
                "No active workers right now; last session `{}` finished {:?}.",
                last.session_id, last.outcome
            ),
            None => "All sessions are idle; no active workers or pending approvals.".to_owned(),
        };
    }

    let mut session_ids: Vec<&String> = belief.active_sessions.keys().collect();
    session_ids.sort();

    let mut parts = Vec::new();
    for id in session_ids {
        let s = &belief.active_sessions[id];
        let detail = match &s.summary {
            Some(summary) if !summary.is_empty() => format!(
                "{} ({:?}, step {}: {})",
                s.session_id, s.state, s.active_step, summary
            ),
            _ if !s.active_tools.is_empty() => format!(
                "{} ({:?}, step {}, tools: {})",
                s.session_id,
                s.state,
                s.active_step,
                s.active_tools.join(", ")
            ),
            _ => format!("{} ({:?}, step {})", s.session_id, s.state, s.active_step),
        };
        parts.push(detail);
    }

    if belief.pending_awakeables.is_empty() {
        format!("Active sessions ({}): {}.", parts.len(), parts.join("; "))
    } else {
        format!(
            "Active sessions ({}): {}. Pending approvals: {}.",
            parts.len(),
            parts.join("; "),
            belief.pending_awakeables.len()
        )
    }
}

fn format_fast_dispatch_ack(session_id: &str, epoch: u64, belief: &BeliefSnapshot) -> String {
    match belief.active_sessions.get(session_id) {
        Some(existing) if existing.state == SessionState::Running => format!(
            "Steering active session `{session_id}` (step {}, epoch {epoch}).",
            existing.active_step
        ),
        _ => format!("On it — dispatched to `{session_id}` (epoch {epoch})."),
    }
}
