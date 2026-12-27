//! General User Model (GUM) tracking user flow state, active context, and propositions.

use crate::{PresenceError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Coarse attentional state inferred from ambient observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowState {
    DeepFocus,
    #[default]
    Active,
    Idle,
    InCall,
}

/// Confidence-weighted proposition about the user's current context or preferences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GumProposition {
    pub key: String,
    pub statement: String,
    pub confidence: f32,
    pub updated_ms: u64,
}

/// Point-in-time snapshot of the user's General User Model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GumSnapshot {
    pub flow_state: FlowState,
    pub active_window: Option<String>,
    pub active_task: Option<String>,
    pub propositions: Vec<GumProposition>,
}

impl GumSnapshot {
    /// Look up a proposition by key.
    pub fn proposition(&self, key: &str) -> Option<&GumProposition> {
        self.propositions.iter().find(|p| p.key == key)
    }
}

#[derive(Debug, Default)]
struct GumInner {
    flow_state: FlowState,
    active_window: Option<String>,
    active_task: Option<String>,
    propositions: HashMap<String, GumProposition>,
}

/// Thread-safe General User Model updated from ambient observations and snapshotable
/// in microseconds.
#[derive(Clone, Debug, Default)]
pub struct GumStore {
    inner: Arc<RwLock<GumInner>>,
}

impl GumStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_flow(flow_state: FlowState) -> Self {
        Self {
            inner: Arc::new(RwLock::new(GumInner {
                flow_state,
                ..Default::default()
            })),
        }
    }

    /// Update the active window and optional inferred task from desktop/a11y signals,
    /// transitioning `FlowState` when the window indicates a call, idle lock, or focus context.
    pub async fn observe_window(&self, window: impl Into<String>, active_task: Option<String>) {
        let window = window.into();
        let trimmed = window.trim();
        if trimmed.is_empty() {
            return;
        }
        let inferred_flow = infer_flow_from_window(trimmed);
        let mut guard = self.inner.write().await;
        tracing::trace!(window = %trimmed, task = ?active_task, ?inferred_flow, "gum observed active window");
        if guard.flow_state != inferred_flow {
            tracing::debug!(from = ?guard.flow_state, to = ?inferred_flow, window = %trimmed, "gum flow state inferred from window");
            guard.flow_state = inferred_flow;
        }
        guard.active_window = Some(window);
        if active_task.is_some() {
            guard.active_task = active_task;
        }
    }

    /// Update the user's current attentional flow state.
    pub async fn observe_flow(&self, flow_state: FlowState) {
        let mut guard = self.inner.write().await;
        if guard.flow_state != flow_state {
            tracing::debug!(from = ?guard.flow_state, to = ?flow_state, "gum flow state changed");
            guard.flow_state = flow_state;
        }
    }

    /// Insert or update a confidence-weighted proposition (`confidence` in `[0.0, 1.0]`).
    pub async fn upsert_proposition(
        &self,
        key: impl Into<String>,
        statement: impl Into<String>,
        confidence: f32,
        updated_ms: u64,
    ) -> Result<()> {
        let key = key.into();
        if key.trim().is_empty() {
            return Err(PresenceError::InvalidInput(
                "proposition key must not be empty".to_owned(),
            ));
        }
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(PresenceError::InvalidInput(format!(
                "proposition confidence `{confidence}` must be finite and within [0.0, 1.0]"
            )));
        }

        let prop = GumProposition {
            key: key.clone(),
            statement: statement.into(),
            confidence,
            updated_ms,
        };
        let mut guard = self.inner.write().await;
        guard.propositions.insert(key, prop);
        Ok(())
    }

    /// Record that the user dismissed a proactive interruption for `key`, decaying
    /// confidence in interrupting on that topic.
    pub async fn record_dismissal(&self, key: impl Into<String>, updated_ms: u64) {
        let key = key.into();
        let mut guard = self.inner.write().await;
        if let Some(existing) = guard.propositions.get_mut(&key) {
            existing.confidence = (existing.confidence * 0.65).max(0.05);
            existing.updated_ms = updated_ms;
        } else {
            guard.propositions.insert(
                key.clone(),
                GumProposition {
                    key: key.clone(),
                    statement: format!("user dismissed notification `{key}`"),
                    confidence: 0.25,
                    updated_ms,
                },
            );
        }
        tracing::debug!(key = %key, "recorded gum notification dismissal");
    }

    /// Take a consistent snapshot of the current user model.
    pub async fn snapshot(&self) -> GumSnapshot {
        let guard = self.inner.read().await;
        let mut propositions: Vec<GumProposition> = guard.propositions.values().cloned().collect();
        propositions.sort_by(|a, b| a.key.cmp(&b.key));
        GumSnapshot {
            flow_state: guard.flow_state,
            active_window: guard.active_window.clone(),
            active_task: guard.active_task.clone(),
            propositions,
        }
    }
}

/// Infer a coarse [`FlowState`] from an active desktop window title or class.
pub fn infer_flow_from_window(window: &str) -> FlowState {
    let lower = window.trim().to_ascii_lowercase();
    if [
        "zoom",
        "google meet",
        "microsoft teams",
        "webex",
        "jitsi",
        "facetime",
        "huddle",
        "in call",
        "meeting",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return FlowState::InCall;
    }

    if [
        "hyprlock",
        "swaylock",
        "i3lock",
        "xscreensaver",
        "gnome-screensaver",
        "screensaver",
        "lock screen",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return FlowState::Idle;
    }

    if [
        "neovim",
        "nvim",
        "vim",
        "emacs",
        "vscode",
        "visual studio code",
        "cursor",
        "zed",
        "rustrover",
        "intellij",
        "clion",
        "goland",
        "pycharm",
        "helix",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return FlowState::DeepFocus;
    }

    FlowState::Active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gum_store_transitions_flow_state_on_window_and_flow_observations() {
        let gum = GumStore::new();
        assert_eq!(gum.snapshot().await.flow_state, FlowState::Active);

        gum.observe_window("neovim", Some("editing gum.rs".into()))
            .await;
        let snap = gum.snapshot().await;
        assert_eq!(snap.flow_state, FlowState::DeepFocus);
        assert_eq!(snap.active_window.as_deref(), Some("neovim"));
        assert_eq!(snap.active_task.as_deref(), Some("editing gum.rs"));

        gum.observe_window("Zoom Meeting", None).await;
        assert_eq!(gum.snapshot().await.flow_state, FlowState::InCall);

        gum.observe_window("hyprlock", None).await;
        assert_eq!(gum.snapshot().await.flow_state, FlowState::Idle);

        gum.observe_window("Firefox", None).await;
        assert_eq!(gum.snapshot().await.flow_state, FlowState::Active);

        // Empty window observations are ignored without clobbering state.
        gum.observe_flow(FlowState::DeepFocus).await;
        gum.observe_window("   ", None).await;
        assert_eq!(gum.snapshot().await.flow_state, FlowState::DeepFocus);
    }
}
